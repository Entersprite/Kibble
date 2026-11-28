use super::google_auth::{append_proof, cookie_value, wiz_fields};
use super::{CookieStore, GoogleRpc, RpcError, RpcResponse, rpc::cancelled, sensitive_header};
use reqwest::{
    Url,
    header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, ORIGIN},
};
use serde_json::json;
use std::{
    string::{String, ToString},
    time::Duration,
};
use tokio::sync::watch;

const DIRECTORY_URL: &str = concat!(
    "https://people-pa.clients6.google.com/$rpc/",
    "google.internal.people.v2.minimal.PeopleApiAutocompleteMinimalService/ListAutocompletions"
);
const MAXIMUM_REPLY: usize = 1024 * 1024;
const MAXIMUM_SHELL: usize = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct PeopleKey {
    needed: watch::Sender<bool>,
    state: watch::Sender<Key>,
}

enum Key {
    Pending,
    Resolved(Option<String>),
}

impl Default for PeopleKey {
    fn default() -> Self {
        Self {
            needed: watch::Sender::new(false),
            state: watch::Sender::new(Key::Pending),
        }
    }
}

impl GoogleRpc {
    pub(crate) fn with_people_key(self, bootstrap_key: Option<String>) -> Self {
        if let Some(key) = bootstrap_key.filter(|key| valid_key(key)) {
            self.people_key.state.send_replace(Key::Resolved(Some(key)));
        }
        self
    }

    /// The provider owns the single fallback request. Superseded searches
    /// drop their wait without discarding the account's shell lookup.
    pub(crate) async fn resolve_people_key(
        &self,
        mut cookies: impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
    ) {
        if !matches!(*self.people_key.state.borrow(), Key::Pending) {
            return;
        }
        let mut needed = self.people_key.needed.subscribe();
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopped| *stopped) => return,
            _ = needed.wait_for(|needed| *needed) => {},
        }
        let result = self.home_key(&mut cookies, shutdown).await;
        self.people_key.state.send_replace(Key::Resolved(result));
    }

    pub(crate) async fn list_people(
        &self,
        query: &str,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        timestamp: impl FnOnce() -> i64,
    ) -> Result<RpcResponse, RpcError> {
        if cancelled(&shutdown) {
            return Err(RpcError::CancelledBeforeSend);
        }
        let mut state = self.people_key.state.subscribe();
        if matches!(*state.borrow(), Key::Pending) {
            self.people_key.needed.send_if_modified(|needed| {
                if *needed {
                    return false;
                }
                *needed = true;
                true
            });
        }
        let key = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopped| *stopped) => return Err(RpcError::CancelledBeforeSend),
            state = state.wait_for(|key| matches!(key, Key::Resolved(_))) => {
                let state = state.map_err(|_| RpcError::RequestCredentials)?;
                match &*state {
                    Key::Resolved(Some(key)) => key.clone(),
                    _ => return Err(RpcError::RequestCredentials),
                }
            }
        };
        let url = self.people_url()?;
        let origin = self.base.origin().ascii_serialization();
        let account = self
            .base
            .path()
            .strip_prefix("/u/")
            .and_then(|rest| rest.trim_end_matches('/').parse::<u32>().ok())
            .unwrap_or_default();
        let body = json!([
            query,
            null,
            null,
            ["DYNAMITE_WEB"],
            40,
            null,
            null,
            [null, null, [null, 2]],
            ["DYNAMITE_WEB", null, 2]
        ]);
        let mut request = self
            .client
            .post(url.clone())
            .timeout(TIMEOUT)
            .header(CONTENT_TYPE, "application/json+protobuf")
            .header(ORIGIN, &origin)
            .header(
                "x-goog-api-key",
                sensitive_header(&key).map_err(|_| RpcError::RequestCredentials)?,
            )
            .header("x-user-agent", "grpc-web-javascript/0.1")
            .header("x-goog-authuser", account)
            .body(body.to_string());
        if let Some(cookie) = cookies
            .cookie_header(&url)
            .map_err(|_| RpcError::RequestCredentials)?
        {
            if let Some(proof) = authorization(&cookie, &origin, timestamp()) {
                request = request.header(
                    AUTHORIZATION,
                    sensitive_header(&proof).map_err(|_| RpcError::RequestCredentials)?,
                );
            }
            request = request.header(
                COOKIE,
                sensitive_header(&cookie).map_err(|_| RpcError::RequestCredentials)?,
            );
        }
        self.send(
            request.build().map_err(|_| RpcError::InvalidRequest)?,
            MAXIMUM_REPLY,
            cookies,
            shutdown,
        )
        .await
    }

    async fn home_key(
        &self,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Option<String> {
        let url = self.base.join("app/home").ok()?;
        let mut request = self.client.get(url.clone()).timeout(TIMEOUT);
        if let Some(cookie) = cookies.cookie_header(&url).ok()? {
            request = request.header(COOKIE, sensitive_header(&cookie).ok()?);
        }
        let response = self
            .send(request.build().ok()?, MAXIMUM_SHELL, cookies, shutdown)
            .await
            .ok()?;
        if response.status != 200 {
            return None;
        }
        shell_key(&response.body)
    }

    fn people_url(&self) -> Result<Url, RpcError> {
        #[cfg(test)]
        if let Some(endpoint) = &self.people_endpoint {
            return Ok(endpoint.clone());
        }
        Url::parse(DIRECTORY_URL).map_err(|_| RpcError::InvalidRequest)
    }
}

#[cfg(test)]
impl super::WebChannelHttp {
    pub(crate) fn with_people_endpoint(mut self, endpoint: Url) -> Self {
        self.people_endpoint = Some(endpoint);
        self
    }
}

fn authorization(cookie: &str, origin: &str, timestamp: i64) -> Option<String> {
    let scoped = cookie_value(cookie, "SAPISID")?;
    let mut header = String::new();
    append_proof(&mut header, "SAPISIDHASH", scoped, origin, timestamp);
    Some(header)
}

fn valid_key(key: &str) -> bool {
    (1..=4096).contains(&key.len()) && key.bytes().all(|byte| byte.is_ascii_graphic())
}

fn shell_key(body: &[u8]) -> Option<String> {
    wiz_fields(body)?
        .get("Tzliq")?
        .as_str()
        .filter(|key| valid_key(key))
        .map(String::from)
}
