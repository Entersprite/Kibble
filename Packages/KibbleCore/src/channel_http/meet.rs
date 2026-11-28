//! Meet account RPCs using the verified provider's scoped cookies.

pub(crate) mod device;

use super::{CookieStore, GoogleRpc, RpcError, RpcResponse, google_auth, sensitive_header};
use crate::protobuf::read_field;
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Url,
    header::{
        ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, ETAG, HeaderMap, HeaderValue,
        ORIGIN, REFERER,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    time::Duration,
    vec,
    vec::Vec,
};
use tokio::sync::watch;
use uuid::Uuid;

const ORIGIN_URL: &str = "https://meet.google.com";
const HOST: &str = "meet.google.com";
const RPC_PREFIX: &str = "/$rpc/google.rtc.meetings.v1.";
const MEETING_TOKEN: &str = "x-goog-meeting-token";
const DEBUG_ID: &str = "x-goog-meeting-debugid";
pub(crate) const RPC_BODY_LIMIT: usize = 1_000_000;

pub(crate) fn normalized_code(input: &str) -> Option<&str> {
    // Validate the spelling before URL normalization can erase dot segments or escapes.
    let rest = input.strip_prefix("https://")?;
    let (authority, path) = rest.split_once('/')?;
    if input.len() > 2048
        || input.contains('#')
        || !(authority.eq_ignore_ascii_case(HOST)
            || authority
                .strip_suffix(":443")
                .is_some_and(|host| host.eq_ignore_ascii_case(HOST)))
    {
        return None;
    }
    let path = path.split('?').next()?;
    let path = path.strip_prefix("meet/").unwrap_or(path);
    let code = path.strip_suffix('/').unwrap_or(path);
    valid_code(code).then_some(code)
}

fn valid_code(code: &str) -> bool {
    code.len() == 12
        && code.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 3 | 8) {
                byte == b'-'
            } else {
                byte.is_ascii_lowercase()
            }
        })
}

pub(crate) struct Configuration {
    page: Url,
    account: u32,
    api_key: String,
    rtc: String,
    debug: String,
    stream: Option<(u64, String)>,
}

struct ResolvedLink {
    configuration: Configuration,
    response: RpcResponse,
    token: HeaderValue,
    url: String,
    space_name: String,
}

/// Memory-only handoff to the platform call driver. This is never a client reply.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JoinResolution {
    #[serde(skip)]
    pub url: String,
    #[serde(skip)]
    pub space_name: String,
    api_key: String,
    account_index: u32,
    referer: String,
    rtc_client_id: String,
    debug_id: String,
    stream_application: Option<u64>,
    stream_client_version: Option<String>,
    space_response: String,
    token: String,
}

/// Selectors for the platform's private continuation of one admitted call.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceRpc {
    method: String,
    token: Option<String>,
    device_extension: bool,
    timeout_milliseconds: u64,
    pub transition: Option<device::Intent>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceReply {
    pub status: u16,
    pub token: Option<String>,
    pub debug_id: Option<String>,
    pub etag: Option<String>,
}

struct Rpc<'a> {
    method: &'a str,
    body: Vec<u8>,
    identifier: Option<String>,
    token: Option<HeaderValue>,
    device_extension: bool,
    timeout: Duration,
}

impl<'a> Rpc<'a> {
    fn new(method: &'a str, body: Vec<u8>) -> Self {
        Self {
            method,
            body,
            identifier: None,
            token: None,
            device_extension: false,
            timeout: Duration::from_secs(20),
        }
    }
}

impl DeviceRpc {
    pub(crate) fn method(&self) -> &str {
        &self.method
    }

    pub(crate) fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub(crate) fn validate_intent(&self, body: &[u8]) -> Result<(), RpcError> {
        self.validate(body)?;
        match &self.transition {
            Some(intent)
                if body.is_empty()
                    && self.device_extension == intent.has_device_extension()
                    && self.method == intent.method() =>
            {
                Ok(())
            }
            Some(_) => Err(RpcError::InvalidRequest),
            None if self.method == device::REGISTER => Err(RpcError::InvalidRequest),
            None => Ok(()),
        }
    }
    pub(crate) fn is_invite(&self) -> bool {
        self.method == "MeetingInviteService/CreateMeetingInvite"
    }

    pub(crate) fn is_cancel_invite(&self) -> bool {
        self.method == "MeetingInviteService/CancelMeetingInvite"
    }

    pub(crate) fn invites(body: &[u8], space: &str, peer: &str, request: Option<Uuid>) -> bool {
        let Some(id) = field(body, 12).ok().flatten().and_then(clean_text) else {
            return false;
        };
        if id.len() != 36
            || !Uuid::parse_str(id).is_ok_and(|id| request.is_none_or(|request| id == request))
        {
            return false;
        }
        let mut target = Vec::new();
        append_text(&mut target, 2, peer);
        let mut expected = Vec::new();
        append_text(&mut expected, 1, space);
        expected.push(18);
        varint(&mut expected, target.len() as u64);
        expected.extend_from_slice(&target);
        expected.extend_from_slice(&[24, 2, 32, 1]);
        append_text(&mut expected, 12, id);
        body == expected
    }

    pub(crate) fn cancels_invite(body: &[u8], id: &str) -> bool {
        let mut expected = Vec::new();
        append_text(&mut expected, 1, id);
        body == expected
    }

    pub(crate) fn accepted_invite(body: &[u8]) -> Option<String> {
        let decoded = STANDARD.decode(body.trim_ascii()).ok()?;
        let id = field(&decoded, 1).ok().flatten().and_then(clean_text)?;
        (id.len() <= 1024).then(|| id.into())
    }

    pub(crate) fn validate(&self, body: &[u8]) -> Result<(), RpcError> {
        const METHODS: &[&str] = &[
            "MediaSessionService/CreateMediaSession",
            "MeetingBreakoutStateService/ConfigureBreakoutSessions",
            "MeetingBreakoutStateService/InitializeBreakoutState",
            "MeetingCalendarAgendaService/FetchCalendarEvent",
            "MeetingDeviceService/BlockUser",
            "MeetingDeviceService/BulkUpdateMeetingDevices",
            "MeetingDeviceService/ChangeMeetingRole",
            "MeetingDeviceService/CreateMeetingDevice",
            "MeetingDeviceService/CreateTokenForSecondary",
            "MeetingDeviceService/UpdateMeetingDevice",
            "MeetingHandRaiseService/ClearHandRaises",
            "MeetingHandRaiseService/CreateHandRaise",
            "MeetingHandRaiseService/DeleteHandRaise",
            "MeetingInviteService/CancelMeetingInvite",
            "MeetingInviteService/CreateMeetingInvite",
            "MeetingPollService/CreatePoll",
            "MeetingPollService/SubmitPollAnswer",
            "MeetingPollService/UpdatePoll",
            "MeetingQuestionService/CastQuestionVote",
            "MeetingQuestionService/CreateQuestion",
            "MeetingQuestionService/UpdateQuestion",
            "MeetingSpaceService/EndConference",
            "MeetingSpaceService/SyncMeetingSpaceCollections",
            "MeetingSpaceService/UpdateMeetingSpace",
            "MeetingUserService/GetSmartNotesEligibilities",
            "MeetingUserService/GetUser",
        ];
        if !METHODS.contains(&self.method.as_str())
            || !(1..=20_000).contains(&self.timeout_milliseconds)
            || body.len() > RPC_BODY_LIMIT
            || self
                .token
                .as_ref()
                .is_some_and(|value| value.is_empty() || value.len() > 8192)
            || (self.token.is_none() && self.method != "MediaSessionService/CreateMediaSession")
            || (self.device_extension && !self.method.starts_with("MeetingDeviceService/"))
        {
            return Err(RpcError::InvalidRequest);
        }
        Ok(())
    }
}

pub(crate) struct MeetingLinks<'a, C> {
    pub api: &'a GoogleRpc,
    pub cookies: &'a mut C,
    pub shutdown: watch::Receiver<bool>,
}

impl<C: CookieStore> MeetingLinks<'_, C> {
    pub(crate) async fn decline(&mut self, ring: &super::meet_push::Ring) -> Result<(), RpcError> {
        let client = ring.client.as_deref().ok_or(RpcError::RequestCredentials)?;
        let mut token = ring
            .token
            .as_deref()
            .and_then(numbered_token)
            .ok_or(RpcError::RequestCredentials)?;
        let mut body = Vec::new();
        append_text(&mut body, 1, &ring.id);
        append_text(&mut body, 2, client);
        let config = self.configuration().await?;
        if ring.source != 2 {
            let mut receipt = body.clone();
            receipt.extend_from_slice(&[24, 1, 32, 2]);
            let mut rpc = Rpc::new("MeetingInviteService/LogEvent", receipt);
            rpc.token = Some(token.1.clone());
            rpc.timeout = Duration::from_secs(3);
            if let Ok((_, Some(next))) = self
                .rpc(&config, rpc, |headers| {
                    response_token(headers).and_then(|value| numbered_token(value.to_str().ok()?))
                })
                .await
            {
                if next.0 > token.0 {
                    token = next;
                }
            }
        }
        let mut rpc = Rpc::new("MeetingInviteService/DeclineMeetingInvite", body);
        rpc.token = Some(token.1);
        let (response, ()) = self.rpc(&config, rpc, |_| ()).await?;
        if response.status != 200 {
            return Err(RpcError::Transport);
        }
        Ok(())
    }

    pub async fn create(&mut self) -> Result<String, RpcError> {
        let config = self.configuration().await?;
        let (response, ()) = self
            .rpc(
                &config,
                Rpc::new("MeetingSpaceService/CreateMeetingSpace", vec![64, 1]),
                |_| (),
            )
            .await?;
        let body = decode(&response)?;
        Ok(space_url(&body)?.into())
    }

    pub async fn preview(&mut self, code: &str) -> Result<Option<String>, RpcError> {
        let Some(link) = self.resolve(code).await? else {
            return Ok(None);
        };
        let (response, ()) = self
            .rpc(
                &link.configuration,
                Rpc {
                    token: Some(link.token),
                    timeout: Duration::from_secs(5),
                    ..Rpc::new(
                        "MeetingCalendarAgendaService/FetchCalendarEvent",
                        Vec::new(),
                    )
                },
                |_| (),
            )
            .await?;
        let body = decode(&response)?;
        let Some(event) = field(&body, 1)? else {
            return Ok(None);
        };
        if let Some(link) = field(event, 17)? {
            if clean_text(link).and_then(normalized_code) != Some(code) {
                return Ok(None);
            }
        }
        Ok(field(event, 5)
            .ok()
            .flatten()
            .and_then(clean_text)
            .filter(|title| title.len() <= 1024)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(String::from))
    }

    pub async fn resolve_join(
        &mut self,
        code: &str,
    ) -> Result<(JoinResolution, Configuration), RpcError> {
        let link = self
            .resolve(code)
            .await?
            .ok_or(RpcError::ResponseCredentials)?;
        Self::prepare_join(link)
    }

    /// The provider has already verified the conversation and selected
    /// an existing reference or an explicit quiet huddle start.
    pub(crate) async fn resolve_conversation(
        &mut self,
        group: &str,
        existing: Option<&str>,
        directed: bool,
    ) -> Result<(JoinResolution, Configuration), RpcError> {
        let call = match existing {
            Some(reference) => offered_rpc(reference)?,
            None => {
                if !valid_reference(group) {
                    return Err(RpcError::InvalidRequest);
                }
                let mut body = if directed {
                    vec![8, 2, 16, 1]
                } else {
                    vec![8, 0, 16, 2]
                };
                append_text(&mut body, 7, group);
                Rpc::new("MeetingSpaceService/ResolveForHangoutsChat", body)
            }
        };
        Self::prepare_join(self.resolve_space(call).await?)
    }

    fn prepare_join(link: ResolvedLink) -> Result<(JoinResolution, Configuration), RpcError> {
        let token = link
            .token
            .to_str()
            .map_err(|_| RpcError::ResponseCredentials)?;
        if token.len() > 8192 {
            return Err(RpcError::ResponseCredentials);
        }
        let configuration = link.configuration;
        let (stream_application, stream_client_version) = configuration
            .stream
            .clone()
            .map_or((None, None), |(application, version)| {
                (Some(application), Some(version))
            });
        let resolution = JoinResolution {
            url: link.url,
            space_name: link.space_name,
            api_key: configuration.api_key.clone(),
            account_index: configuration.account,
            referer: configuration.page.as_str().into(),
            rtc_client_id: configuration.rtc.clone(),
            debug_id: configuration.debug.clone(),
            stream_application,
            stream_client_version,
            space_response: core::str::from_utf8(link.response.body.trim_ascii())
                .map_err(|_| RpcError::ResponseCredentials)?
                .into(),
            token: token.into(),
        };
        Ok((resolution, configuration))
    }

    pub(crate) async fn device_rpc(
        &mut self,
        config: &Configuration,
        call: &DeviceRpc,
        body: Vec<u8>,
    ) -> Result<(DeviceReply, Vec<u8>), RpcError> {
        call.validate(&body)?;
        let rpc = Rpc {
            token: call
                .token
                .as_deref()
                .map(sensitive_header)
                .transpose()
                .map_err(|_| RpcError::InvalidRequest)?,
            device_extension: call.device_extension,
            timeout: Duration::from_millis(call.timeout_milliseconds),
            ..Rpc::new(&call.method, body)
        };
        let (response, (token, debug_id, etag)) = self
            .rpc(config, rpc, |headers| {
                let token = response_token(headers).and_then(|value| bounded_header(&value, 8192));
                let debug = headers
                    .get(DEBUG_ID)
                    .and_then(|value| bounded_header(value, 128));
                let etag = headers
                    .get(ETAG)
                    .and_then(|value| bounded_header(value, 256));
                (token, debug, etag)
            })
            .await?;
        Ok((
            DeviceReply {
                status: response.status,
                token,
                debug_id,
                etag,
            },
            response.body,
        ))
    }

    async fn resolve(&mut self, code: &str) -> Result<Option<ResolvedLink>, RpcError> {
        if !valid_code(code) {
            return Err(RpcError::InvalidRequest);
        }
        let link = self.resolve_space(offered_rpc(code)?).await?;
        Ok((normalized_code(&link.url) == Some(code)).then_some(link))
    }

    async fn resolve_space(&mut self, rpc: Rpc<'_>) -> Result<ResolvedLink, RpcError> {
        let config = self.configuration().await?;
        let (response, token) = self.rpc(&config, rpc, response_token).await?;
        let body = decode(&response)?;
        let token = token.ok_or(RpcError::ResponseCredentials)?;
        let url = space_url(&body)?.into();
        let space_name = field(&body, 1)?
            .and_then(clean_text)
            .ok_or(RpcError::ResponseCredentials)?
            .into();
        Ok(ResolvedLink {
            configuration: config,
            response,
            token,
            url,
            space_name,
        })
    }

    async fn configuration(&mut self) -> Result<Configuration, RpcError> {
        let account: u32 = self
            .api
            .base
            .path()
            .strip_prefix("/u/")
            .and_then(|path| path.trim_end_matches('/').parse().ok())
            .unwrap_or_default();
        let mut page = Url::parse(ORIGIN_URL).map_err(|_| RpcError::InvalidRequest)?;
        page.set_path("/call");
        page.query_pairs_mut()
            .append_pair("authuser", &account.to_string())
            .append_pair("hl", "en")
            .append_pair("mc", "CgA=")
            .append_pair("origin", "https://chat.google.com");
        let url = self.endpoint(page.path(), page.query())?;
        let mut scope = url.clone();
        scope.set_query(None);
        let mut builder = self
            .api
            .client
            .get(url.clone())
            .timeout(Duration::from_secs(20));
        if let Some(cookie) = self
            .cookies
            .cookie_header(&scope)
            .map_err(|_| RpcError::RequestCredentials)?
        {
            builder = builder.header(
                COOKIE,
                sensitive_header(&cookie).map_err(|_| RpcError::RequestCredentials)?,
            );
        }
        let response = self
            .api
            .send(
                builder.build().map_err(|_| RpcError::InvalidRequest)?,
                2_000_000,
                self.cookies,
                self.shutdown.clone(),
            )
            .await?;
        if response.status != 200 {
            return Err(RpcError::Transport);
        }
        let api_key = shell_key(&response.body).ok_or(RpcError::RequestCredentials)?;
        let rtc = rtc_header(&response.body).ok_or(RpcError::RequestCredentials)?;
        let id = Uuid::new_v4().simple().to_string();
        Ok(Configuration {
            page,
            account,
            api_key,
            rtc,
            debug: format!("dbg_web_{}", &id[..12]),
            stream: stream_metadata(&response.body),
        })
    }

    async fn rpc<T>(
        &mut self,
        config: &Configuration,
        rpc: Rpc<'_>,
        select: impl FnOnce(&HeaderMap) -> T,
    ) -> Result<(RpcResponse, T), RpcError> {
        let Rpc {
            method,
            body,
            identifier,
            token,
            device_extension,
            timeout,
        } = rpc;
        let url = self.endpoint(&format!("{RPC_PREFIX}{method}"), None)?;
        let cookie = self
            .cookies
            .cookie_header(&url)
            .map_err(|_| RpcError::RequestCredentials)?
            .ok_or(RpcError::RequestCredentials)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| RpcError::RequestCredentials)?
            .as_secs() as i64;
        let authorization =
            browser_authorization(&cookie, stamp).ok_or(RpcError::RequestCredentials)?;
        let mut builder = self
            .api
            .client
            .post(url)
            .timeout(timeout)
            .header(ACCEPT, "*/*")
            .header(CONTENT_TYPE, "application/x-protobuf")
            .header(CONTENT_LENGTH, body.len())
            .header(ORIGIN, ORIGIN_URL)
            .header(REFERER, config.page.as_str())
            .header(
                COOKIE,
                sensitive_header(&cookie).map_err(|_| RpcError::RequestCredentials)?,
            )
            .header(
                AUTHORIZATION,
                sensitive_header(&authorization).map_err(|_| RpcError::RequestCredentials)?,
            )
            .header(
                "x-goog-api-key",
                sensitive_header(&config.api_key).map_err(|_| RpcError::RequestCredentials)?,
            )
            .header("x-goog-authuser", config.account)
            .header("x-goog-encode-response-if-executable", "base64")
            .header(DEBUG_ID, &config.debug)
            .header("x-goog-meeting-rtcclient", &config.rtc);
        if let Some(identifier) = identifier {
            builder = builder.header("x-goog-meeting-identifier", identifier);
        }
        if let Some(token) = token {
            builder = builder.header(MEETING_TOKEN, token);
        }
        if device_extension {
            builder = builder.header("x-goog-ext-174067345-bin", "CgIIAw==");
        }
        self.api
            .send_with(
                builder
                    .body(body)
                    .build()
                    .map_err(|_| RpcError::InvalidRequest)?,
                RPC_BODY_LIMIT,
                self.cookies,
                self.shutdown.clone(),
                select,
            )
            .await
    }

    fn endpoint(&self, path: &str, query: Option<&str>) -> Result<Url, RpcError> {
        #[cfg(test)]
        let fixture = self.api.meet_endpoint.as_ref();
        #[cfg(not(test))]
        let fixture: Option<&Url> = None;
        let mut url = match fixture {
            Some(base) => base.clone(),
            None => Url::parse(ORIGIN_URL).map_err(|_| RpcError::InvalidRequest)?,
        };
        url.set_path(path);
        url.set_query(query);
        Ok(url)
    }
}

fn offered_rpc(reference: &str) -> Result<Rpc<'static>, RpcError> {
    if !valid_reference(reference) {
        return Err(RpcError::InvalidRequest);
    }
    let mut body = Vec::new();
    append_text(&mut body, 1, reference);
    let mut identifier = vec![8, 2];
    append_text(&mut identifier, 2, reference);
    Ok(Rpc {
        identifier: Some(STANDARD.encode(identifier)),
        ..Rpc::new("MeetingSpaceService/ResolveMeetingSpace", body)
    })
}

pub(crate) fn valid_reference(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn response_token(headers: &HeaderMap) -> Option<HeaderValue> {
    let mut tokens = headers.get_all(MEETING_TOKEN).iter();
    let mut token = tokens.next()?.clone();
    if token.is_empty() || tokens.next().is_some() {
        return None;
    }
    token.set_sensitive(true);
    Some(token)
}

fn numbered_token(value: &str) -> Option<(u64, HeaderValue)> {
    if value.len() > 16384 || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return None;
    }
    let (ordinal, body) = value.split_once(';')?;
    if body.is_empty() {
        return None;
    }
    Some((ordinal.parse().ok()?, sensitive_header(value).ok()?))
}

fn bounded_header(value: &HeaderValue, maximum: usize) -> Option<String> {
    value
        .to_str()
        .ok()
        .filter(|value| (1..=maximum).contains(&value.len()))
        .map(String::from)
}

#[cfg(test)]
impl super::WebChannelHttp {
    pub(crate) fn with_meet_endpoint(mut self, endpoint: Url) -> Self {
        self.meet_endpoint = Some(endpoint);
        self
    }
}

fn browser_authorization(cookie: &str, timestamp: i64) -> Option<String> {
    let third = google_auth::cookie_value(cookie, "__Secure-3PAPISID");
    let mut result = String::new();
    for (label, value) in [
        (
            "SAPISIDHASH",
            google_auth::cookie_value(cookie, "SAPISID").or(third),
        ),
        (
            "SAPISID1PHASH",
            google_auth::cookie_value(cookie, "__Secure-1PAPISID"),
        ),
        ("SAPISID3PHASH", third),
    ] {
        if let Some(value) = value {
            google_auth::append_proof(&mut result, label, value, ORIGIN_URL, timestamp);
        }
    }
    (!result.is_empty()).then_some(result)
}

fn shell_key(body: &[u8]) -> Option<String> {
    const WIDTH: usize = 39;
    let mut rest = core::str::from_utf8(body).ok()?.as_bytes();
    let mut counts = BTreeMap::new();
    while let Some(start) = rest.windows(4).position(|bytes| bytes == b"AIza") {
        rest = &rest[start..];
        let Some(candidate) = rest.get(..WIDTH) else {
            break;
        };
        if candidate[4..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            *counts.entry(candidate).or_insert(0) += 1;
            rest = &rest[WIDTH..];
        } else {
            rest = &rest[4..];
        }
    }
    let mut repeated = counts.into_iter().filter(|(_, count)| *count >= 2);
    let (key, _) = repeated.next()?;
    if repeated.next().is_some() {
        return None;
    }
    core::str::from_utf8(key).ok().map(String::from)
}

fn rtc_header(body: &[u8]) -> Option<String> {
    let fields = google_auth::wiz_fields(body)?;
    let fields = fields.as_object()?;
    let Some(config) = fields.get("JyGAEc") else {
        return Some(STANDARD.encode([8, 1, 16, 0, 24, 1]));
    };
    let tagged = config.as_str().filter(|tagged| tagged.len() <= 512)?;
    let values: Vec<Value> = serde_json::from_str(&format!("[{}", tagged.get(4..)?)).ok()?;
    if !(3..=7).contains(&values.len()) {
        return None;
    }
    let mut encoded = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if index >= 3 && value.is_null() {
            continue;
        }
        let number = value.as_u64().filter(|value| *value <= i32::MAX as u64)?;
        encoded.push(((index + 1) << 3) as u8);
        varint(&mut encoded, number);
    }
    Some(STANDARD.encode(encoded))
}

fn stream_metadata(html: &[u8]) -> Option<(u64, String)> {
    let mut candidates = html.iter().enumerate().filter_map(|(offset, byte)| {
        if *byte != b'[' {
            return None;
        }
        let array = &html[offset..];
        let after_marker = array[1..].trim_ascii_start().strip_prefix(b"\"hc:cc\"")?;
        after_marker
            .trim_ascii_start()
            .starts_with(b",")
            .then_some(array)
    });
    let shell_array = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let fields =
        serde_json::Deserializer::from_slice(&shell_array[..shell_array.len().min(500_000)])
            .into_iter::<Vec<Value>>()
            .next()?
            .ok()?;
    let kind = fields.get(1)?.as_f64()?;
    let version = fields.get(6)?.as_str()?;
    if !(0.0..=f64::from(i32::MAX)).contains(&kind)
        || kind.fract() != 0.0
        || !(1..=128).contains(&version.len())
        || !version.bytes().all(|byte| (33..=126).contains(&byte))
    {
        return None;
    }
    Some((kind as u64, version.into()))
}

fn decode(response: &RpcResponse) -> Result<Vec<u8>, RpcError> {
    if response.status != 200 {
        return Err(RpcError::Transport);
    }
    STANDARD
        .decode(response.body.trim_ascii())
        .map_err(|_| RpcError::ResponseCredentials)
}

fn field(mut input: &[u8], tag: u64) -> Result<Option<&[u8]>, RpcError> {
    let mut value = None;
    while !input.is_empty() {
        let field = read_field(input).ok_or(RpcError::ResponseCredentials)?;
        if field.number == tag {
            if field.wire_type != 2 || value.is_some() {
                return Err(RpcError::ResponseCredentials);
            }
            value = Some(&input[field.payload_start..field.end]);
        }
        input = &input[field.end..];
    }
    Ok(value)
}

fn clean_text(bytes: &[u8]) -> Option<&str> {
    core::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.is_empty() && !text.contains(['\r', '\n', '\0']))
}

fn space_url(body: &[u8]) -> Result<&str, RpcError> {
    let name = field(body, 1)?
        .and_then(clean_text)
        .ok_or(RpcError::ResponseCredentials)?;
    let code = field(body, 2)?
        .and_then(clean_text)
        .ok_or(RpcError::ResponseCredentials)?;
    let url = field(body, 3)?
        .and_then(clean_text)
        .ok_or(RpcError::ResponseCredentials)?;
    if !name.starts_with("spaces/")
        || !valid_code(code)
        || url.strip_prefix("https://meet.google.com/") != Some(code)
    {
        return Err(RpcError::ResponseCredentials);
    }
    Ok(url)
}

fn append_text(out: &mut Vec<u8>, tag: u64, text: &str) {
    varint(out, tag << 3 | 2);
    varint(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

fn varint(out: &mut Vec<u8>, mut number: u64) {
    while number >= 128 {
        out.push(number as u8 | 128);
        number >>= 7;
    }
    out.push(number as u8);
}
