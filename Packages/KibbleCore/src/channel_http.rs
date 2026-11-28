//! HTTPS adapters for one native Google Chat account.

mod activity;
#[cfg(feature = "service-runtime")]
mod batch;
#[cfg(feature = "service-host")]
pub(crate) mod download;
#[cfg(feature = "service-runtime")]
mod google_auth;
#[cfg(feature = "service-runtime")]
pub(crate) mod meet;
#[cfg(feature = "service-runtime")]
pub(crate) mod meet_push;
#[cfg(feature = "service-runtime")]
mod people;
mod rpc;
#[cfg(test)]
mod tests;
#[cfg(feature = "service-host")]
pub(crate) mod upload;

pub(crate) use activity::ActivitySource;
use activity::Forwarding;
#[cfg(feature = "service-runtime")]
pub(crate) use activity::{ActivityInterests, ActivityPing};
#[cfg(feature = "service-runtime")]
pub use batch::BatchContext;
#[cfg(feature = "service-runtime")]
pub(crate) use batch::{BatchRequest, batch_answer};
#[cfg(feature = "service-host")]
pub use download::{AttachmentRendition, DownloadError, DownloadedAttachment};
pub use rpc::{GoogleRpc, RpcEncoding, RpcError, RpcRequest, RpcResponse};
#[cfg(feature = "service-host")]
pub use upload::UploadError;

use crate::channel_host::{Action, Array, Channel, HttpRequest, ResponseMode, Termination, Ticket};
use core::fmt;
use reqwest::{
    Client, Method, Response, Url,
    header::{CONTENT_TYPE, COOKIE, HeaderValue, REFERER, SET_COOKIE},
    redirect::Policy,
};
use std::{future, string::String, sync::Arc, time::Duration, vec::Vec};
use tokio::{sync::watch, time};

const REFERER_VALUE: &str = "https://chat.google.com/";
const INITIAL_RESPONSE: &str = "x-http-initial-response";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(70);
const NETWORK_FALLBACK: Duration = Duration::from_secs(60);
const MAXIMUM_REGISTRATION_BODY: usize = 1024 * 1024;

/// The account's custody port owns the shared credential jar. Each callback
/// receives the request's cookie scope without its protocol query.
pub trait CookieStore {
    fn cookie_header(&mut self, url: &Url) -> Result<Option<String>, CredentialUnavailable>;
    fn absorb(
        &mut self,
        url: &Url,
        set_cookie: &[HeaderValue],
    ) -> Result<(), CredentialUnavailable>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CredentialUnavailable;

pub struct Signals {
    /// True, or closing the channel, cancels requests, reads and retry waits.
    pub shutdown: watch::Receiver<bool>,
    /// Optional platform reachability. False may defer retries until the
    /// monitor reports true or the offline fallback elapses.
    pub reachable: Option<watch::Receiver<bool>>,
}

pub(crate) struct ChannelSignals {
    pub shutdown: watch::Receiver<bool>,
    pub reachable: Option<watch::Receiver<bool>>,
    pub activity: Option<ActivitySource>,
}

impl From<Signals> for ChannelSignals {
    fn from(signals: Signals) -> Self {
        Self {
            shutdown: signals.shutdown,
            reachable: signals.reachable,
            activity: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Exit {
    Cancelled,
    Terminated(Termination),
}

/// Keep request URLs, session IDs and headers out of transport diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Client,
    Endpoint,
    Credentials,
    Entropy,
    ChannelState,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Client => "could not initialize the WebChannel HTTP client",
            Self::Endpoint => "could not compose the WebChannel endpoint",
            Self::Credentials => "could not use the WebChannel credentials",
            Self::Entropy => "could not generate a WebChannel request identifier",
            Self::ChannelState => "the WebChannel HTTP adapter lost its active operation",
        })
    }
}

impl std::error::Error for Error {}

pub struct WebChannelHttp {
    client: Client,
    base: Url,
    #[cfg(all(test, feature = "service-runtime"))]
    people_endpoint: Option<Url>,
    #[cfg(all(test, feature = "service-runtime"))]
    meet_endpoint: Option<Url>,
    #[cfg(all(test, feature = "service-runtime"))]
    meet_push_endpoint: Option<Url>,
}

pub(crate) enum Receive<'a> {
    Starting,
    Opened(Ticket),
    Arrays(&'a [Array<'a>]),
    #[cfg(feature = "service-runtime")]
    Reconnecting(i64),
}

impl WebChannelHttp {
    /// Restrict the authenticated adapter to the HTTPS Google Chat origin and
    /// the given account address.
    pub fn google(account: Option<u32>, user_agent: &str) -> Result<Self, Error> {
        let mut base = Url::parse(REFERER_VALUE).map_err(|_| Error::Endpoint)?;
        if let Some(account) = account {
            base.set_path(&std::format!("/u/{account}/"));
        }
        Self::new(base, user_agent)
    }

    fn new(base: Url, user_agent: &str) -> Result<Self, Error> {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Self::with_roots(base, user_agent, roots)
    }

    fn with_roots(
        base: Url,
        user_agent: &str,
        roots: rustls::RootCertStore,
    ) -> Result<Self, Error> {
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::Client)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let client = Client::builder()
            .tls_backend_preconfigured(tls)
            .user_agent(user_agent)
            .https_only(base.scheme() == "https")
            .referer(false)
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| Error::Client)?;
        Ok(Self {
            client,
            base,
            #[cfg(all(test, feature = "service-runtime"))]
            people_endpoint: None,
            #[cfg(all(test, feature = "service-runtime"))]
            meet_endpoint: None,
            #[cfg(all(test, feature = "service-runtime"))]
            meet_push_endpoint: None,
        })
    }

    /// Run on a Tokio runtime with I/O and timers enabled. The owner supplies
    /// a synchronous commit callback and retains custody of the cookies.
    /// Cancelling drops a held poll or request before this method returns.
    pub async fn run(
        &self,
        cookies: &mut impl CookieStore,
        signals: Signals,
        mut deliver: impl FnMut(&[Array<'_>]) -> bool,
    ) -> Result<Exit, Error> {
        self.run_resolving(cookies, signals, async |arrays, _| deliver(arrays))
            .await
    }

    /// Hold the validated receive prefix while the provider performs any
    /// addressed reads and commits it. Dropping the run drops both the poll
    /// and its pending delivery. Both request families use the same custody.
    pub async fn run_resolving<C: CookieStore>(
        &self,
        cookies: &mut C,
        signals: Signals,
        mut deliver: impl for<'a> AsyncFnMut(&'a [Array<'a>], &'a mut C) -> bool,
    ) -> Result<Exit, Error> {
        self.run_staged(cookies, signals.into(), async |receive, cookies| {
            Ok(match receive {
                Receive::Starting => true,
                Receive::Opened(ticket) => {
                    let _ = ticket;
                    true
                }
                Receive::Arrays(arrays) => deliver(arrays, cookies).await,
                #[cfg(feature = "service-runtime")]
                Receive::Reconnecting(_) => true,
            })
        })
        .await
    }

    /// Give the owner the first accepted read of each new SID before polling
    /// its body. Same-SID poll rollover only delivers arrays.
    pub(crate) async fn run_staged<C: CookieStore, E: From<Error>>(
        &self,
        cookies: &mut C,
        signals: ChannelSignals,
        receive: impl for<'a> AsyncFnMut(Receive<'a>, &'a mut C) -> Result<bool, E>,
    ) -> Result<Exit, E> {
        let ChannelSignals {
            mut shutdown,
            reachable,
            activity,
        } = signals;
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|cancelled| *cancelled) => Ok(Exit::Cancelled),
            result = self.drive(cookies, reachable, Forwarding::new(activity), receive) => result,
        }
    }

    async fn drive<C: CookieStore, E: From<Error>>(
        &self,
        cookies: &mut C,
        mut reachable: Option<watch::Receiver<bool>>,
        mut forwarding: Forwarding,
        mut receive: impl for<'a> AsyncFnMut(Receive<'a>, &'a mut C) -> Result<bool, E>,
    ) -> Result<Exit, E> {
        let mut channel = Channel::new(10_000 + (random()? % 90_000) as i64);
        let mut poll: Option<(Ticket, Response)> = None;
        let mut step = channel.connect();
        loop {
            if step.retire_stream.is_some() {
                // Requests and timers are awaited here, so no pending task
                // can outlive its operation. The held poll is independent.
                poll = None;
            }
            step = match step.action.ok_or(Error::ChannelState)? {
                Action::Send {
                    ticket,
                    response,
                    request,
                } => {
                    if response == ResponseMode::InitialPing {
                        forwarding.reset(None);
                        if !receive(Receive::Starting, cookies).await? {
                            return Ok(Exit::Terminated(Termination::DeliveryRejected));
                        }
                    }
                    let send = self.prepare(request, cookies)?.send();
                    let head = if response == ResponseMode::OpenStream {
                        let Some(result) = forwarding
                            .while_waiting(self, &mut channel, cookies, send)
                            .await?
                        else {
                            return Ok(Exit::Cancelled);
                        };
                        result
                    } else {
                        send.await
                    };
                    let Ok(mut head) = head else {
                        step = channel.failed(ticket, offline(&reachable));
                        continue;
                    };
                    match response {
                        ResponseMode::Registration => {
                            if drain_registration(&mut head).await {
                                absorb(cookies, &head)?;
                                channel.registered(ticket, &cache_buster()?)
                            } else {
                                channel.failed(ticket, offline(&reachable))
                            }
                        }
                        ResponseMode::OpenStream => {
                            absorb(cookies, &head)?;
                            let next = channel.opened(
                                ticket,
                                i64::from(head.status().as_u16()),
                                head.headers()
                                    .get(INITIAL_RESPONSE)
                                    .map(HeaderValue::as_bytes),
                            );
                            poll = Some((ticket, head));
                            next
                        }
                        ResponseMode::InitialPing => {
                            absorb(cookies, &head)?;
                            drop(head);
                            let next = channel.ping_accepted(ticket);
                            forwarding.reset(Some(ticket));
                            if matches!(next.action, Some(Action::Read { .. }))
                                && !receive(Receive::Opened(ticket), cookies).await?
                            {
                                return Ok(Exit::Terminated(Termination::DeliveryRejected));
                            }
                            next
                        }
                    }
                }
                Action::Read { stream, .. } => {
                    let (_, body) = poll
                        .as_mut()
                        .filter(|(ticket, _)| *ticket == stream)
                        .ok_or(Error::ChannelState)?;
                    let Some(chunk) = forwarding
                        .while_waiting(self, &mut channel, cookies, body.chunk())
                        .await?
                    else {
                        return Ok(Exit::Cancelled);
                    };
                    match chunk {
                        Ok(Some(bytes)) => {
                            let mut failure = None;
                            let next = channel
                                .receive_with(stream, &bytes, async |arrays| {
                                    match receive(Receive::Arrays(arrays), cookies).await {
                                        Ok(accepted) => accepted,
                                        Err(error) => {
                                            failure = Some(error);
                                            false
                                        }
                                    }
                                })
                                .await;
                            if let Some(error) = failure {
                                return Err(error);
                            }
                            next
                        }
                        Ok(None) => channel.ended(stream, &cache_buster()?),
                        Err(_) => channel.failed(stream, offline(&reachable)),
                    }
                }
                Action::Retry {
                    ticket,
                    attempt,
                    await_network,
                    ..
                } => {
                    forwarding.reset(None);
                    #[cfg(feature = "service-runtime")]
                    if !receive(Receive::Reconnecting(attempt), cookies).await? {
                        return Ok(Exit::Terminated(Termination::DeliveryRejected));
                    }
                    if await_network {
                        wait_for_network(&mut reachable).await;
                    } else {
                        time::sleep(backoff(attempt, random()?)).await;
                    }
                    channel.retry(ticket)
                }
                Action::Terminated(reason) => return Ok(Exit::Terminated(reason)),
                Action::Finished => return Ok(Exit::Cancelled),
            };
        }
    }

    fn prepare(
        &self,
        request: HttpRequest,
        cookies: &mut impl CookieStore,
    ) -> Result<reqwest::RequestBuilder, Error> {
        let mut url = self
            .base
            .join(request.metadata.path)
            .map_err(|_| Error::Endpoint)?;
        let method = if request.metadata.post {
            Method::POST
        } else {
            Method::GET
        };
        let cookie = cookies
            .cookie_header(&url)
            .map_err(|_| Error::Credentials)?;
        url.set_query(Some(&request.query));
        let mut send = self
            .client
            .request(method, url)
            .header(REFERER, REFERER_VALUE);
        if let Some(cookie) = cookie.as_deref().and_then(channel_cookie) {
            let cookie = sensitive_header(&cookie).map_err(|_| Error::Credentials)?;
            send = send.header(COOKIE, cookie);
        }
        if let Some(content_type) = request.metadata.content_type {
            send = send.header(CONTENT_TYPE, content_type);
        }
        if let Some(body) = request.body {
            send = send.body(body);
        }
        Ok(send)
    }
}

fn sensitive_header(value: &str) -> Result<HeaderValue, reqwest::header::InvalidHeaderValue> {
    let mut header = HeaderValue::from_str(value)?;
    header.set_sensitive(true);
    Ok(header)
}

fn channel_cookie(header: &str) -> Option<String> {
    let scoped = header
        .split(';')
        .map(str::trim)
        .filter(|part| {
            !part.is_empty()
                && part
                    .split_once('=')
                    .is_none_or(|(name, _)| name.trim_end() != "COMPASS")
        })
        .collect::<Vec<_>>()
        .join("; ");
    (!scoped.is_empty()).then_some(scoped)
}

fn absorb(cookies: &mut impl CookieStore, response: &Response) -> Result<(), Error> {
    let cookies_set: Vec<_> = response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .cloned()
        .map(|mut cookie| {
            cookie.set_sensitive(true);
            cookie
        })
        .collect();
    if cookies_set.is_empty() {
        return Ok(());
    }
    let mut scope = response.url().clone();
    scope.set_query(None);
    cookies
        .absorb(&scope, &cookies_set)
        .map_err(|_| Error::Credentials)
}

async fn drain_registration(response: &mut Response) -> bool {
    let mut remaining = MAXIMUM_REGISTRATION_BODY;
    loop {
        match response.chunk().await {
            Ok(Some(bytes)) if bytes.len() <= remaining => remaining -= bytes.len(),
            Ok(None) => return true,
            _ => return false,
        }
    }
}

fn offline(reachable: &Option<watch::Receiver<bool>>) -> bool {
    reachable.as_ref().is_some_and(|status| !*status.borrow())
}

async fn wait_for_network(reachable: &mut Option<watch::Receiver<bool>>) {
    let _ = time::timeout(NETWORK_FALLBACK, async {
        if let Some(reachable) = reachable {
            if reachable.wait_for(|online| *online).await.is_ok() {
                return;
            }
        }
        future::pending::<()>().await;
    })
    .await;
}

fn backoff(attempt: i64, randomness: u64) -> Duration {
    let exponent = attempt.saturating_sub(1).clamp(0, 6) as u32;
    Duration::from_millis(((500u64 << exponent) + randomness % 251).min(32_000))
}

fn cache_buster() -> Result<String, Error> {
    let mut value = random()?;
    let mut digits = [b'0'; 13];
    let mut start = digits.len();
    for digit in digits.iter_mut().rev() {
        *digit = b"0123456789abcdefghijklmnopqrstuvwxyz"[(value % 36) as usize];
        start -= 1;
        value /= 36;
        if value == 0 {
            break;
        }
    }
    Ok(String::from_utf8(digits[start..].to_vec()).expect("cache buster is ASCII"))
}

fn random() -> Result<u64, Error> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| Error::Entropy)?;
    Ok(u64::from_ne_bytes(bytes))
}
