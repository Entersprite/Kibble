use super::{CookieStore, WebChannelHttp, absorb, sensitive_header};
use crate::api_wire::{base64_whitespace, looks_base64, write_query};
use base64::{Engine, alphabet, engine::general_purpose};
use core::fmt;
use reqwest::{
    Client, Request, Url,
    header::{CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HeaderMap},
};
use std::{
    borrow::Cow,
    format,
    string::String,
    sync::atomic::{AtomicI64, Ordering},
    time::Duration,
    vec::Vec,
};
use tokio::sync::watch;

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 16 * 1024 * 1024;
const BASE64: general_purpose::GeneralPurpose = general_purpose::GeneralPurpose::new(
    &alphabet::STANDARD,
    general_purpose::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

pub struct GoogleRpc {
    pub(super) client: Client,
    pub(super) base: Url,
    api_key: String,
    counter: AtomicI64,
    #[cfg(feature = "service-runtime")]
    pub(super) batch: Option<super::BatchContext>,
    #[cfg(feature = "service-runtime")]
    pub(super) batch_counter: AtomicI64,
    #[cfg(feature = "service-runtime")]
    authentication_lost: Option<watch::Sender<bool>>,
    #[cfg(feature = "service-runtime")]
    pub(super) people_key: super::people::PeopleKey,
    #[cfg(all(test, feature = "service-runtime"))]
    pub(super) people_endpoint: Option<Url>,
    #[cfg(all(test, feature = "service-runtime"))]
    pub(super) meet_endpoint: Option<Url>,
    #[cfg(all(test, feature = "service-runtime"))]
    pub(super) meet_push_endpoint: Option<Url>,
}

impl WebChannelHttp {
    /// Reuse this account's HTTPS origin and connection pool. Keep one API
    /// client for the account session so its request counter survives calls.
    pub fn rpc(&self, api_key: String) -> GoogleRpc {
        GoogleRpc {
            client: self.client.clone(),
            base: self.base.clone(),
            api_key,
            counter: AtomicI64::new(0),
            #[cfg(feature = "service-runtime")]
            batch: None,
            #[cfg(feature = "service-runtime")]
            batch_counter: AtomicI64::new(0),
            #[cfg(feature = "service-runtime")]
            authentication_lost: None,
            #[cfg(feature = "service-runtime")]
            people_key: super::people::PeopleKey::default(),
            #[cfg(all(test, feature = "service-runtime"))]
            people_endpoint: self.people_endpoint.clone(),
            #[cfg(all(test, feature = "service-runtime"))]
            meet_endpoint: self.meet_endpoint.clone(),
            #[cfg(all(test, feature = "service-runtime"))]
            meet_push_endpoint: self.meet_push_endpoint.clone(),
        }
    }
}

pub struct RpcRequest<'a> {
    /// Supplied by the Google provider adapter. A single RPC name, never a URL.
    pub method: &'a str,
    pub body: Vec<u8>,
    pub xsrf_token: Option<&'a str>,
    /// Maximum decoded HTTP body size. The adapter also applies its own cap.
    pub maximum_response_bytes: usize,
}

pub struct RpcResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RpcEncoding {
    Raw,
    Base64,
}

impl RpcResponse {
    /// Try decoded base64 before its raw fallback when the shape matches.
    /// An empty acknowledgement has no candidates.
    pub fn candidates(&self) -> impl Iterator<Item = (RpcEncoding, Cow<'_, [u8]>)> {
        let body = self.body.as_slice();
        let decoded = decode_base64(body);
        decoded
            .map(|bytes| (RpcEncoding::Base64, Cow::Owned(bytes)))
            .into_iter()
            .chain((!body.is_empty()).then_some((RpcEncoding::Raw, Cow::Borrowed(body))))
    }
}

fn decode_base64(body: &[u8]) -> Option<Vec<u8>> {
    if !looks_base64(body) {
        return None;
    }
    let encoded: Vec<_> = body
        .iter()
        .copied()
        .filter(|&byte| !base64_whitespace(byte))
        .collect();
    let end = match encoded.iter().position(|&byte| byte == b'=') {
        None => encoded.len(),
        Some(pad) => match pad % 4 {
            // An extra padding-only block can follow complete quartets.
            0 if pad > 0 && encoded[pad..].iter().all(|&byte| byte == b'=') => pad,
            // A complete padded quartet terminates decoding.
            2 if encoded.get(pad + 1) == Some(&b'=') => pad + 2,
            3 => pad + 1,
            _ => return None,
        },
    };
    BASE64.decode(&encoded[..end]).ok()
}

/// Refusal reasons carry no request address, credential or response contents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RpcError {
    InvalidRequest,
    CounterExhausted,
    RequestCredentials,
    CancelledBeforeSend,
    Cancelled,
    Transport,
    ResponseCredentials,
    ResponseTooLarge,
}

impl RpcError {
    /// Only errors with positive pre-transmission evidence can be recorded
    /// as a durable non-submission.
    pub fn definitely_not_sent(self) -> bool {
        matches!(
            self,
            Self::InvalidRequest
                | Self::CounterExhausted
                | Self::RequestCredentials
                | Self::CancelledBeforeSend
        )
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidRequest => "invalid Google Chat API request",
            Self::CounterExhausted => "Google Chat API request counter exhausted",
            Self::RequestCredentials => "could not authorize the Google Chat API request",
            Self::CancelledBeforeSend => "Google Chat API request cancelled before dispatch",
            Self::Cancelled => "Google Chat API request cancelled after dispatch",
            Self::Transport => "Google Chat API transport failed",
            Self::ResponseCredentials => "could not record rotated Google Chat credentials",
            Self::ResponseTooLarge => "Google Chat API response exceeded its size limit",
        })
    }
}

impl std::error::Error for RpcError {}

impl GoogleRpc {
    #[cfg(feature = "service-runtime")]
    pub(crate) fn observe_authentication_loss(mut self, signal: watch::Sender<bool>) -> Self {
        self.authentication_lost = Some(signal);
        self
    }

    /// Issues one HTTPS request without redirects or retries. The caller owns
    /// the provider attempt and interprets the status and typed response.
    pub async fn call(
        &self,
        request: RpcRequest<'_>,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<RpcResponse, RpcError> {
        if cancelled(&shutdown) {
            return Err(RpcError::CancelledBeforeSend);
        }
        let maximum = request.maximum_response_bytes.min(MAX_BODY);
        let request = self.prepare(request, cookies)?;
        self.send(request, maximum, cookies, shutdown).await
    }

    pub(super) async fn send(
        &self,
        request: Request,
        maximum: usize,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<RpcResponse, RpcError> {
        self.send_with(request, maximum, cookies, shutdown, |_| ())
            .await
            .map(|(response, ())| response)
    }

    pub(super) async fn send_with<T>(
        &self,
        request: Request,
        maximum: usize,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        select: impl FnOnce(&HeaderMap) -> T,
    ) -> Result<(RpcResponse, T), RpcError> {
        if cancelled(&shutdown) {
            return Err(RpcError::CancelledBeforeSend);
        }
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|cancelled| *cancelled) => Err(RpcError::Cancelled),
            result = self.exchange(request, maximum, cookies, select) => result,
        }
    }

    pub(super) fn prepare(
        &self,
        request: RpcRequest<'_>,
        cookies: &mut impl CookieStore,
    ) -> Result<Request, RpcError> {
        let method = request.method;
        let valid_method = method == "mark_Topic_mute_state"
            || ((1..=64).contains(&method.len())
                && method.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                }));
        if !valid_method || request.body.len() > MAX_BODY {
            return Err(RpcError::InvalidRequest);
        }
        let mut url = self
            .base
            .join(&format!("api/{method}"))
            .map_err(|_| RpcError::InvalidRequest)?;
        let cookie = cookies
            .cookie_header(&url)
            .map_err(|_| RpcError::RequestCredentials)?;
        let counter = self
            .counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                old.checked_add(1)
            })
            .map_err(|_| RpcError::CounterExhausted)?
            + 1;
        let mut query = Vec::new();
        write_query(counter, self.api_key.as_bytes(), |bytes| {
            query.extend_from_slice(bytes)
        });
        url.set_query(Some(
            core::str::from_utf8(&query).expect("API query is ASCII"),
        ));
        let mut builder = self
            .client
            .post(url)
            .timeout(TIMEOUT)
            .header(CONTENT_TYPE, "application/x-protobuf")
            // Google requires an explicit length even for an empty protobuf POST.
            .header(CONTENT_LENGTH, request.body.len())
            .header("x-goog-encode-response-if-executable", "base64");
        if let Some(value) = cookie {
            builder = builder.header(
                COOKIE,
                sensitive_header(&value).map_err(|_| RpcError::RequestCredentials)?,
            );
        }
        if let Some(token) = request.xsrf_token {
            builder = builder.header(
                "x-framework-xsrf-token",
                sensitive_header(token).map_err(|_| RpcError::RequestCredentials)?,
            );
        }
        builder
            .body(request.body)
            .build()
            .map_err(|_| RpcError::InvalidRequest)
    }

    async fn exchange<T>(
        &self,
        request: Request,
        maximum: usize,
        cookies: &mut impl CookieStore,
        select: impl FnOnce(&HeaderMap) -> T,
    ) -> Result<(RpcResponse, T), RpcError> {
        #[cfg(feature = "service-runtime")]
        let chat_origin = request.url().origin() == self.base.origin();
        let mut response = self
            .client
            .execute(request)
            .await
            .map_err(|_| RpcError::Transport)?;
        absorb(cookies, &response).map_err(|_| RpcError::ResponseCredentials)?;
        let metadata = select(response.headers());
        if response
            .content_length()
            .is_some_and(|bytes| bytes > maximum as u64)
        {
            return Err(RpcError::ResponseTooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| RpcError::Transport)? {
            if chunk.len() > maximum - body.len() {
                return Err(RpcError::ResponseTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        let status = response.status().as_u16();
        #[cfg(feature = "service-runtime")]
        if let Some(signal) = self
            .authentication_lost
            .as_ref()
            .filter(|_| chat_origin && status == 401)
        {
            signal.send_replace(true);
        }
        Ok((RpcResponse { status, body }, metadata))
    }
}

pub(super) fn cancelled(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}
