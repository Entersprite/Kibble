//! Account-scoped Meet prefix subscriptions on the Signaler endpoint.

mod wire;
pub(crate) use wire::{Event, Ring};

use super::{
    CookieStore, GoogleRpc, RpcError, absorb,
    google_auth::{append_proof, cookie_value, wiz_fields},
    sensitive_header,
};
use crate::{
    channel_request::percent_encode,
    webchannel::{Frame, inspect_frame},
};
use reqwest::{
    RequestBuilder, Response, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, ORIGIN, REFERER},
};
use serde_json::{Value, json};
use std::{
    string::{String, ToString},
    time::{Duration, SystemTime, UNIX_EPOCH},
    vec::Vec,
};
use tokio::time;
use uuid::Uuid;

const ORIGIN_URL: &str = "https://chat.google.com";
const ENDPOINT: &str = "https://signaler-pa.clients6.google.com/punctual/";
const MAXIMUM_BODY: usize = 1_000_000;
const MAXIMUM_SHELL: usize = 3_000_000;
const TIMEOUT: Duration = Duration::from_secs(20);
const POLL_TIMEOUT: Duration = Duration::from_secs(70);

pub(crate) fn endpoint(api: &GoogleRpc) -> Option<Url> {
    #[cfg(test)]
    if let Some(endpoint) = &api.meet_push_endpoint {
        return Some(endpoint.clone());
    }
    (api.base.scheme() == "https").then(|| Url::parse(ENDPOINT).expect("fixed HTTPS endpoint"))
}

#[cfg(test)]
impl super::WebChannelHttp {
    pub(crate) fn with_meet_push_endpoint(mut self, endpoint: Url) -> Self {
        self.meet_push_endpoint = Some(endpoint);
        self
    }
}

struct Config {
    key: String,
    project: String,
    topic: String,
}

impl Config {
    fn from_shell(body: &[u8]) -> Option<Self> {
        let shell = wiz_fields(body)?;
        if shell["qwAQke"] != "DynamiteWebUi" {
            return None;
        }
        let environment = &shell["TyXQle"];
        if !environment.is_null()
            && environment
                .as_f64()
                .or_else(|| environment.as_str()?.trim().parse().ok())
                != Some(1.0)
        {
            return None;
        }
        Some(Self {
            key: wire::identifier(shell["wU9aJb"].as_str()?, 256)?.into(),
            project: wire::identifier(shell["pZ68sc"].as_str()?, 256)?.into(),
            topic: shell["ttqQxf"]
                .as_str()
                .filter(|topic| (1..=2048).contains(&topic.len()))?
                .into(),
        })
    }

    fn envelope(&self) -> Value {
        json!([
            null,
            null,
            null,
            [9, 5],
            null,
            [[self.project], [null, 1], [[[self.topic]]]]
        ])
    }

    fn first_watch(&self) -> String {
        let mut envelope = self.envelope();
        envelope.as_array_mut().expect("fixed envelope").extend([
            Value::Null,
            Value::Null,
            json!(1),
        ]);
        json!([[[1, envelope, null, 1]]]).to_string()
    }
}

struct Channel {
    session: String,
    sid: String,
    aid: i64,
}

pub(crate) struct Watch<'a, C> {
    pub api: &'a GoogleRpc,
    pub cookies: &'a mut C,
    pub endpoint: Url,
}

impl<C: CookieStore> Watch<'_, C> {
    pub async fn run(
        &mut self,
        mut deliver: impl FnMut(Event) -> Result<(), RpcError>,
    ) -> Result<(), RpcError> {
        let config = self.configuration().await?;
        let mut channel = self.open(&config, &mut deliver).await?;
        let mut empty = 0;
        loop {
            let count = self.poll(&config, &mut channel, &mut deliver).await?;
            empty = if count == 0 {
                core::cmp::min(empty + 1, 5)
            } else {
                0
            };
            time::sleep(Duration::from_secs(1 << empty)).await;
        }
    }

    async fn configuration(&mut self) -> Result<Config, RpcError> {
        let url = self
            .api
            .base
            .join("app/home")
            .map_err(|_| RpcError::InvalidRequest)?;
        let builder = self
            .api
            .client
            .get(url.clone())
            .timeout(TIMEOUT)
            .header(REFERER, super::REFERER_VALUE);
        let request = self.auth(builder, url, false)?;
        let mut response = exchange(self.api, self.cookies, request).await?;
        let body = collect(&mut response, MAXIMUM_SHELL).await?;
        Config::from_shell(&body).ok_or(RpcError::ResponseCredentials)
    }

    async fn open(
        &mut self,
        config: &Config,
        deliver: &mut impl FnMut(Event) -> Result<(), RpcError>,
    ) -> Result<Channel, RpcError> {
        let url = self.url("v1/chooseServer", &[("key", &config.key)])?;
        let builder = self
            .api
            .client
            .post(url.clone())
            .timeout(TIMEOUT)
            .header(CONTENT_TYPE, "application/json+protobuf")
            .body(json!([config.envelope(), null, null, 0, 0]).to_string());
        let request = self.auth(builder, url, true)?;
        let mut response = exchange(self.api, self.cookies, request).await?;
        let session = collect(&mut response, MAXIMUM_BODY).await?;
        let session: Value =
            serde_json::from_slice(&session).map_err(|_| RpcError::ResponseCredentials)?;
        let session = session[0]
            .as_str()
            .and_then(|value| wire::identifier(value, 4096))
            .ok_or(RpcError::ResponseCredentials)?;
        let nonce = Uuid::new_v4().to_string();
        let url = self.url(
            "multi-watch/channel",
            &[
                ("VER", "8"),
                ("gsessionid", session),
                ("key", &config.key),
                ("RID", "1"),
                ("CVER", "22"),
                ("zx", &nonce),
                ("t", "1"),
            ],
        )?;
        let body = pairs(&[
            ("count", "1"),
            ("ofs", "0"),
            ("req0___data__", &config.first_watch()),
        ]);
        let builder = self
            .api
            .client
            .post(url.clone())
            .timeout(TIMEOUT)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("x-webchannel-content-type", "application/json+protobuf")
            .body(body);
        let request = self.auth(builder, url, true)?;
        let mut response = exchange(self.api, self.cookies, request).await?;
        let mut sid = response
            .headers()
            .get(super::INITIAL_RESPONSE)
            .map(|value| {
                let initial: Value = serde_json::from_slice(value.as_bytes())
                    .map_err(|_| RpcError::ResponseCredentials)?;
                wire::sid(&initial[0][1])
                    .map(String::from)
                    .ok_or(RpcError::ResponseCredentials)
            })
            .transpose()?;
        let body = collect(&mut response, MAXIMUM_BODY).await?;
        let mut aid = 0;
        let mut events = Vec::new();
        let mut arrays = |payload: &[u8]| {
            wire::arrays(payload, &mut aid, |data| {
                if sid.is_none() {
                    sid = wire::sid(data).map(String::from);
                }
                wire::events(data, |event| {
                    events.push(event);
                    Ok(())
                })
            })
        };
        if body.first() == Some(&b'[') {
            arrays(&body)?;
        } else if framed(&body, arrays)? != body.len() {
            return Err(RpcError::ResponseCredentials);
        }
        let channel = Channel {
            session: session.into(),
            sid: sid.ok_or(RpcError::ResponseCredentials)?,
            aid,
        };
        for event in events {
            deliver(event)?;
        }
        Ok(channel)
    }

    async fn poll(
        &mut self,
        config: &Config,
        channel: &mut Channel,
        deliver: &mut impl FnMut(Event) -> Result<(), RpcError>,
    ) -> Result<usize, RpcError> {
        let nonce = Uuid::new_v4().to_string();
        let url = self.url(
            "multi-watch/channel",
            &[
                ("VER", "8"),
                ("gsessionid", &channel.session),
                ("key", &config.key),
                ("RID", "rpc"),
                ("SID", &channel.sid),
                ("AID", &channel.aid.to_string()),
                ("CI", "0"),
                ("TYPE", "xmlhttp"),
                ("zx", &nonce),
                ("t", "1"),
            ],
        )?;
        let builder = self.api.client.get(url.clone()).timeout(POLL_TIMEOUT);
        let request = self.auth(builder, url, true)?;
        let response = self.api.client.execute(request).await;
        let mut response = match response {
            Err(error) if error.is_timeout() => return Ok(0),
            result => checked(self.cookies, result)?,
        };
        let mut pending = Vec::new();
        let mut remaining = MAXIMUM_BODY;
        let mut count = 0usize;
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) if pending.is_empty() => return Ok(count),
                Err(error) if error.is_timeout() && pending.is_empty() => return Ok(count),
                _ => return Err(RpcError::ResponseCredentials),
            };
            if chunk.len() > remaining {
                return Err(RpcError::ResponseTooLarge);
            }
            remaining -= chunk.len();
            pending.extend_from_slice(&chunk);
            let consumed = framed(&pending, |payload| {
                count = count.saturating_add(wire::arrays(payload, &mut channel.aid, |data| {
                    wire::events(data, &mut *deliver)
                })?);
                Ok(count)
            })?;
            pending.drain(..consumed);
        }
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> Result<Url, RpcError> {
        let mut url = self
            .endpoint
            .join(path)
            .map_err(|_| RpcError::InvalidRequest)?;
        url.set_query(Some(&pairs(query)));
        Ok(url)
    }

    fn auth(
        &mut self,
        mut builder: RequestBuilder,
        mut scope: Url,
        watch: bool,
    ) -> Result<reqwest::Request, RpcError> {
        scope.set_query(None);
        let cookie = self
            .cookies
            .cookie_header(&scope)
            .map_err(|_| RpcError::RequestCredentials)?;
        if watch {
            let cookie = cookie.as_deref().ok_or(RpcError::RequestCredentials)?;
            let proof = authorization(cookie).ok_or(RpcError::RequestCredentials)?;
            let account: u32 = self
                .api
                .base
                .path()
                .strip_prefix("/u/")
                .and_then(|rest| rest.trim_end_matches('/').parse().ok())
                .unwrap_or_default();
            builder = builder
                .header(ORIGIN, ORIGIN_URL)
                .header(REFERER, super::REFERER_VALUE)
                .header("x-goog-authuser", account)
                .header(
                    AUTHORIZATION,
                    sensitive_header(&proof).map_err(|_| RpcError::RequestCredentials)?,
                );
        }
        if let Some(cookie) = cookie {
            builder = builder.header(
                COOKIE,
                sensitive_header(&cookie).map_err(|_| RpcError::RequestCredentials)?,
            );
        }
        builder.build().map_err(|_| RpcError::InvalidRequest)
    }
}

async fn exchange(
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    request: reqwest::Request,
) -> Result<Response, RpcError> {
    checked(cookies, api.client.execute(request).await)
}

fn checked(
    cookies: &mut impl CookieStore,
    response: Result<Response, reqwest::Error>,
) -> Result<Response, RpcError> {
    let response = response.map_err(|_| RpcError::Transport)?;
    absorb(cookies, &response).map_err(|_| RpcError::ResponseCredentials)?;
    if response.status().as_u16() != 200 {
        return Err(RpcError::Transport);
    }
    Ok(response)
}

async fn collect(response: &mut Response, maximum: usize) -> Result<Vec<u8>, RpcError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| RpcError::Transport)? {
        if chunk.len() > maximum - body.len() {
            return Err(RpcError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn framed(
    body: &[u8],
    mut deliver: impl FnMut(&[u8]) -> Result<usize, RpcError>,
) -> Result<usize, RpcError> {
    let mut consumed = 0;
    while consumed < body.len() {
        let pending = &body[consumed..];
        match inspect_frame(pending) {
            Frame::Incomplete => break,
            Frame::Complete { payload_start, end } => {
                deliver(&pending[payload_start..end])?;
                consumed += end;
            }
            _ => return Err(RpcError::ResponseCredentials),
        }
    }
    Ok(consumed)
}

fn pairs(pairs: &[(&str, &str)]) -> String {
    let mut output = Vec::new();
    for (key, value) in pairs {
        if !output.is_empty() {
            output.push(b'&');
        }
        output.extend_from_slice(key.as_bytes());
        output.push(b'=');
        percent_encode(value.as_bytes(), &mut |bytes| {
            output.extend_from_slice(bytes)
        });
    }
    String::from_utf8(output).expect("percent encoding is ASCII")
}

fn authorization(cookie: &str) -> Option<String> {
    let first = cookie_value(cookie, "__Secure-1PAPISID");
    let third = cookie_value(cookie, "__Secure-3PAPISID");
    let primary = cookie_value(cookie, "SAPISID").or(third);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs()
        .try_into()
        .ok()?;
    let mut result = String::new();
    for (label, cookie) in [
        ("SAPISIDHASH", primary),
        ("SAPISID1PHASH", first),
        ("SAPISID3PHASH", third),
    ] {
        if let Some(cookie) = cookie {
            append_proof(&mut result, label, cookie, ORIGIN_URL, timestamp);
        }
    }
    (!result.is_empty()).then_some(result)
}
