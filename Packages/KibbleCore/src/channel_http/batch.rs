use super::{CookieStore, GoogleRpc, RpcError, RpcResponse, rpc::cancelled, sensitive_header};
use crate::channel_request::percent_encode;
use reqwest::{
    Request,
    header::{CONTENT_TYPE, COOKIE, ORIGIN},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    string::{String, ToString},
    sync::atomic::Ordering,
    time::Duration,
    vec::Vec,
};
use tokio::sync::watch;

/// Browser page values from the account's verified bootstrap. Intentionally
/// has no Debug implementation because the token and session ID are secrets.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchContext {
    token: String,
    #[serde(rename = "sessionID")]
    session_id: String,
    build_label: String,
    language: String,
}

impl BatchContext {
    pub(crate) fn is_usable(&self) -> bool {
        [
            (&self.token, 8192),
            (&self.session_id, 512),
            (&self.build_label, 512),
            (&self.language, 64),
        ]
        .into_iter()
        .all(|(value, maximum)| {
            (1..=maximum).contains(&value.len()) && !value.chars().any(char::is_control)
        })
    }
}

pub(crate) struct BatchRequest<'a> {
    pub rpc: &'a str,
    pub source: &'a str,
    pub payload: Value,
}

impl GoogleRpc {
    pub(crate) fn with_batch(mut self, context: Option<BatchContext>) -> Self {
        self.batch = context;
        if self.batch.is_some() {
            let base = super::random().unwrap_or(0) % 9_000;
            self.batch_counter
                .store(1_000 + base as i64, Ordering::Relaxed);
        }
        self
    }

    pub(crate) fn supports_batch(&self) -> bool {
        self.batch.is_some()
    }

    pub(crate) async fn call_batch(
        &self,
        input: BatchRequest<'_>,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<RpcResponse, RpcError> {
        if cancelled(&shutdown) {
            return Err(RpcError::CancelledBeforeSend);
        }
        let request = self.prepare_batch(input, cookies)?;
        self.send(request, 4 * 1024 * 1024, cookies, shutdown).await
    }

    fn prepare_batch(
        &self,
        input: BatchRequest<'_>,
        cookies: &mut impl CookieStore,
    ) -> Result<Request, RpcError> {
        let context = self.batch.as_ref().ok_or(RpcError::RequestCredentials)?;
        if !(1..=32).contains(&input.rpc.len())
            || !input.rpc.bytes().all(|byte| byte.is_ascii_alphanumeric())
            || !matches!(input.source, "/app" | "/app/home" | "/app/search")
            || !input.payload.is_array()
        {
            return Err(RpcError::InvalidRequest);
        }
        let payload =
            serde_json::to_string(&input.payload).map_err(|_| RpcError::InvalidRequest)?;
        if payload.len() > 1024 * 1024 {
            return Err(RpcError::InvalidRequest);
        }
        let request_id = self
            .batch_counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(100_000)
            })
            .map_err(|_| RpcError::CounterExhausted)?
            + 100_000;
        let id = request_id.to_string();
        let query = pairs(&[
            ("rpcids", input.rpc),
            ("source-path", input.source),
            ("f.sid", &context.session_id),
            ("bl", &context.build_label),
            ("hl", &context.language),
            ("soc-app", "1"),
            ("soc-platform", "1"),
            ("soc-device", "1"),
            ("_reqid", &id),
            ("rt", "c"),
        ]);
        let envelope = json!([[[input.rpc, payload, null, "generic"]]]).to_string();
        let mut body = pairs(&[("f.req", &envelope), ("at", &context.token)]);
        body.push('&');
        let mut url = self
            .base
            .join("/_/DynamiteWebUi/data/batchexecute")
            .map_err(|_| RpcError::InvalidRequest)?;
        let cookie = cookies
            .cookie_header(&url)
            .map_err(|_| RpcError::RequestCredentials)?
            .filter(|value| !value.is_empty())
            .ok_or(RpcError::RequestCredentials)?;
        let origin = url.origin().ascii_serialization();
        url.set_query(Some(&query));
        self.client
            .post(url)
            .timeout(Duration::from_secs(30))
            .header(
                CONTENT_TYPE,
                "application/x-www-form-urlencoded;charset=UTF-8",
            )
            .header("x-same-domain", "1")
            .header(ORIGIN, origin)
            .header(
                COOKIE,
                sensitive_header(&cookie).map_err(|_| RpcError::RequestCredentials)?,
            )
            .body(body)
            .build()
            .map_err(|_| RpcError::InvalidRequest)
    }
}

fn pairs(fields: &[(&str, &str)]) -> String {
    let mut text = Vec::new();
    for (index, (key, value)) in fields.iter().enumerate() {
        if index != 0 {
            text.push(b'&');
        }
        percent_encode(key.as_bytes(), &mut |bytes| text.extend_from_slice(bytes));
        text.push(b'=');
        percent_encode(value.as_bytes(), &mut |bytes| text.extend_from_slice(bytes));
    }
    String::from_utf8(text).expect("percent encoding is ASCII")
}

/// A complete anti-XSSI reply must contain exactly one addressed result and
/// that result must carry a JSON list without an RPC error.
pub(crate) fn batch_answer(body: &[u8], rpc: &str) -> Option<Vec<Value>> {
    let mut bytes = body.strip_prefix(b")]}'")?;
    let mut result = None;
    while let Some(start) = bytes.iter().position(|byte| *byte == b'[') {
        if !frame_prefix(&bytes[..start]) {
            return None;
        }
        let mut stream =
            serde_json::Deserializer::from_slice(&bytes[start..]).into_iter::<Vec<Value>>();
        let rows = stream.next()?.ok()?;
        bytes = &bytes[start + stream.byte_offset()..];
        for row in rows {
            if row[0] != "wrb.fr" || row[1] != rpc {
                continue;
            }
            if result.is_some() {
                return None;
            }
            if let Some(error) = row.get(5).filter(|error| !error.is_null()) {
                if error
                    .as_array()
                    .and_then(|error| error.first())
                    .and_then(Value::as_i64)
                    != Some(0)
                {
                    return None;
                }
            }
            result = Some(serde_json::from_str::<Vec<Value>>(row[2].as_str()?).ok()?);
        }
    }
    bytes
        .iter()
        .all(u8::is_ascii_whitespace)
        .then_some(result)
        .flatten()
}

fn frame_prefix(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| byte.is_ascii_whitespace() || byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addressed_batch_answer_requires_complete_unambiguous_frames() {
        let succeeded = r#")]}'[["wrb.fr","azPJGe","[]",null,null,[0]]]"#;
        assert_eq!(
            batch_answer(succeeded.as_bytes(), "azPJGe"),
            Some(Vec::new())
        );
        for refused in [
            r#"[["wrb.fr","azPJGe","[]"]]"#,
            r#")]}'[["wrb.fr","azPJGe","[]",null,null,[3]]]"#,
            r#")]}'[["wrb.fr","azPJGe","null"]]"#,
            r#")]}'[["wrb.fr","azPJGe","[]"],["wrb.fr","azPJGe","[]"]]"#,
            r#")]}'[["wrb.fr","azPJGe","[]"]]["#,
        ] {
            assert!(batch_answer(refused.as_bytes(), "azPJGe").is_none());
        }
    }
}
