#[cfg(feature = "service-runtime")]
use super::own_status::Part;
use super::{
    GoogleLiveError, GoogleLiveSession, GoogleRecoveryError, GoogleRecoveryTarget,
    ProviderDelivery, ProviderIngressError,
    cursor::{Cursor, CursorError, RecoveredRevisions, Scope},
    directory::{self, Directory, Rows},
    live::LiveClaim,
    own_status::{Availability, OwnStatus},
    proto,
    recovery::build_header,
};
use crate::{
    channel_http::{
        ChannelSignals, CookieStore, Exit, GoogleRpc, RpcError, RpcRequest, Signals, WebChannelHttp,
    },
    service_wire::host::{projection, records::equivalent},
    storage::Error,
};
use chrono::{DateTime, Utc};
use prost_reflect::{Value as WireValue, prost::Message};
use serde_json::{Value, json};
use std::{format, string::String, vec, vec::Vec};
use tokio::sync::watch;

const IDENTITY_BYTES: usize = 64 * 1024;
const DIRECTORY_BYTES: usize = 16 * 1024 * 1024;
const MAX_GROUP_CATCH_UP: usize = 64;
const MAX_SCOPED_INVALIDATIONS: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GoogleStartupError {
    Session(GoogleLiveError),
    Recovery(GoogleRecoveryError),
    Ingress(ProviderIngressError),
    Transport(RpcError),
    HttpStatus(u16),
    InvalidIdentity,
    AccountMismatch,
    InvalidDirectory,
    CheckpointCapacity,
}

impl From<GoogleLiveError> for GoogleStartupError {
    fn from(error: GoogleLiveError) -> Self {
        Self::Session(error)
    }
}

impl From<crate::channel_http::Error> for GoogleStartupError {
    fn from(error: crate::channel_http::Error) -> Self {
        Self::Session(error.into())
    }
}

impl From<GoogleRecoveryError> for GoogleStartupError {
    fn from(error: GoogleRecoveryError) -> Self {
        Self::Recovery(error)
    }
}

impl From<ProviderIngressError> for GoogleStartupError {
    fn from(error: ProviderIngressError) -> Self {
        Self::Ingress(error)
    }
}

impl From<Error> for GoogleStartupError {
    fn from(error: Error) -> Self {
        Self::Ingress(error.into())
    }
}

impl GoogleLiveSession<'_> {
    /// Verify the account before opening WebChannel. Reconcile and recover with
    /// each new session's poll held before consuming and acknowledging events.
    pub async fn run_synchronized<C: CookieStore>(
        &self,
        transport: &WebChannelHttp,
        cookies: &mut C,
        signals: Signals,
        clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Exit, GoogleStartupError> {
        let api = transport.rpc(self.api_key.into());
        self.run_synchronized_using(transport, &api, cookies, signals.into(), clock)
            .await
    }

    pub(in crate::service_wire::host) async fn run_synchronized_using<C: CookieStore>(
        &self,
        transport: &WebChannelHttp,
        api: &GoogleRpc,
        cookies: &mut C,
        signals: ChannelSignals,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Exit, GoogleStartupError> {
        if *signals.shutdown.borrow() || signals.shutdown.has_changed().is_err() {
            return Ok(Exit::Cancelled);
        }
        let _claim = LiveClaim::acquire(&self.provider.live)?;
        let mut shutdown = signals.shutdown.clone();
        let mut member = Some(tokio::select! {
            biased;
            _ = shutdown.wait_for(|cancelled| *cancelled) => return Ok(Exit::Cancelled),
            result = self.verify_account(api, cookies, signals.shutdown.clone(), &mut clock) => result?,
        });
        self.run_claimed(
            transport,
            api,
            cookies,
            signals,
            clock,
            async |api, cookies, shutdown, clock| {
                let verified = match member.take() {
                    Some(status) => status,
                    None => {
                        let mut status = self
                            .verify_account(api, cookies, shutdown.clone(), clock)
                            .await?;
                        if !status.complete {
                            status.availability = None;
                        }
                        status
                    }
                };
                self.synchronize(&verified, api, cookies, shutdown, clock())
                    .await
            },
        )
        .await
    }

    async fn verify_account(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        clock: &mut dyn FnMut() -> DateTime<Utc>,
    ) -> Result<OwnStatus, GoogleStartupError> {
        let (member, checkpoint) = {
            let mut host = self.host()?;
            let (account, _) = host.provider_binding(self.provider)?;
            (account.self_id, host.provider_checkpoint(self.provider)?)
        };
        if matches!(
            Cursor::read(checkpoint.as_deref(), &member),
            Err(CursorError::AccountMismatch)
        ) {
            return self.reject_account();
        }
        #[cfg(feature = "service-runtime")]
        let availability_revision = self
            .own_state()?
            .and_then(|state| state.read_revision(Part::Availability));
        let proof = self
            .read_startup(
                api,
                cookies,
                shutdown,
                RpcRequest {
                    method: "get_self_user_status",
                    body: Vec::new(),
                    xsrf_token: self.xsrf_token,
                    maximum_response_bytes: IDENTITY_BYTES,
                },
                |body| OwnStatus::decode(body, clock()),
            )
            .await?
            .ok_or(GoogleStartupError::InvalidIdentity)?;
        if !equivalent(&proof.member, &member) {
            return self.reject_account();
        }
        Ok(OwnStatus {
            member,
            #[cfg(feature = "service-runtime")]
            availability_revision,
            ..proof
        })
    }

    async fn synchronize(
        &self,
        identity: &OwnStatus,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        now: DateTime<Utc>,
    ) -> Result<RecoveredRevisions, GoogleStartupError> {
        let member = &identity.member;
        let checkpoint = self.host()?.provider_checkpoint(self.provider)?;
        let cursor = match Cursor::read(checkpoint.as_deref(), member) {
            Ok(cursor) => Some(cursor),
            Err(CursorError::MissingBaseline | CursorError::Invalid) => None,
            Err(CursorError::AccountMismatch) => return self.reject_account(),
        };
        let before = self.cached_directory()?;
        let directory = self
            .read_directory(api, cookies, shutdown.clone(), now)
            .await?;

        let user = directory.user;
        let skipped = directory.skipped;
        let mut changes = Changes::plan(&directory, cursor.as_ref());
        let (updated, invalidation) = match cursor {
            None => {
                let baseline = Cursor::baseline(member, user, directory.groups.clone());
                (
                    Some(encode_cursor(&baseline)?),
                    Some(json!({"type":"historyInvalidated"})),
                )
            }
            Some(mut cursor) if changes.groups.len() > MAX_GROUP_CATCH_UP => {
                let groups = core::mem::take(&mut changes.groups);
                for (id, revision) in &groups {
                    cursor.advance(Scope::Group(id), *revision);
                }
                let ids: Vec<_> = groups
                    .iter()
                    .take(MAX_SCOPED_INVALIDATIONS)
                    .map(|(id, _)| id)
                    .collect();
                let invalidation = if groups.len() <= MAX_SCOPED_INVALIDATIONS {
                    json!({"type":"historyInvalidated","conversationIDs":ids})
                } else {
                    json!({"type":"historyInvalidated"})
                };
                (Some(encode_cursor(&cursor)?), Some(invalidation))
            }
            Some(_) => (None, None),
        };

        {
            let mut host = self.host()?;
            let (_, binding) = host.provider_binding(self.provider)?;
            let (updated_directory, cached_member) = binding.database.read(|storage| {
                let current = directory::table(projection::conversations(storage)?)?;
                let update = directory.merge(storage, &current, &before)?;
                Ok((update, projection::account_member(storage, member)?))
            })?;
            let mut events = Vec::new();
            events.extend(
                updated_directory
                    .map(|rows| json!({"type":"conversationsChanged","conversations":rows})),
            );
            events.push(json!({"type":"selfIdentified", "member":cached_member.unwrap_or_else(|| json!({"id":member,"kind":"human"}))}));
            let availability = identity.availability;
            #[cfg(feature = "service-runtime")]
            let own_state = binding
                .runtime
                .as_ref()
                .map(|runtime| runtime.own_state.clone());
            #[cfg(feature = "service-runtime")]
            let availability = availability.filter(|_| {
                own_state.as_ref().is_none_or(|state| {
                    identity.availability_revision.is_some()
                        && state.read_revision(Part::Availability) == identity.availability_revision
                })
            });
            events.extend(availability.and_then(Availability::event));
            events.extend(invalidation);
            events.push(directory_details(skipped));
            events.push(resource("history", "catchingUp", None));
            self.commit_startup(
                &mut host,
                events,
                checkpoint.as_deref(),
                updated.as_deref().or(checkpoint.as_deref()),
                now,
            )?;
            #[cfg(feature = "service-runtime")]
            if let Some((state, availability)) = own_state.zip(availability) {
                state.reconcile(availability);
            }
        }

        let mut recovered = RecoveredRevisions::default();
        if changes.user {
            if let Some(range) = self
                .recover_scope(
                    api,
                    cookies,
                    shutdown.clone(),
                    GoogleRecoveryTarget::User { through: user },
                    now,
                )
                .await?
            {
                recovered.remember(Scope::User, range);
            }
        }
        for (id, revision) in changes.groups {
            if let Some(range) = self
                .recover_scope(
                    api,
                    cookies,
                    shutdown.clone(),
                    GoogleRecoveryTarget::Group {
                        conversation: &id,
                        through: revision,
                    },
                    now,
                )
                .await?
            {
                recovered.remember(Scope::Group(&id), range);
            }
        }

        let mut host = self.host()?;
        let checkpoint = host.provider_checkpoint(self.provider)?;
        self.commit_startup(
            &mut host,
            vec![resource("history", "ready", None)],
            checkpoint.as_deref(),
            checkpoint.as_deref(),
            now,
        )?;
        #[cfg(feature = "service-runtime")]
        {
            let (_, binding) = host.provider_binding(self.provider)?;
            if let Some(status) = binding.runtime.as_mut() {
                status.directory_completed_at = Some(now);
            }
        }
        Ok(recovered)
    }

    pub(super) async fn read_directory(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        now: DateTime<Utc>,
    ) -> Result<Directory, GoogleStartupError> {
        self.read_startup(
            api,
            cookies,
            shutdown,
            RpcRequest {
                method: "paginated_world",
                body: directory_request(),
                xsrf_token: self.xsrf_token,
                maximum_response_bytes: DIRECTORY_BYTES,
            },
            |body| Directory::decode(body, now),
        )
        .await?
        .ok_or(GoogleStartupError::InvalidDirectory)
    }

    fn cached_directory(&self) -> Result<Rows, GoogleStartupError> {
        let mut host = self.host()?;
        let (_, binding) = host.provider_binding(self.provider)?;
        let rows = binding.database.read(projection::conversations)?;
        directory::table(rows).map_err(Into::into)
    }

    fn reject_account<T>(&self) -> Result<T, GoogleStartupError> {
        self.host()?.close_provider(self.provider);
        Err(GoogleStartupError::AccountMismatch)
    }

    async fn read_startup<R>(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        request: RpcRequest<'_>,
        mut decode: impl FnMut(&[u8]) -> Option<R>,
    ) -> Result<Option<R>, GoogleStartupError> {
        self.authorize()?;
        let response = api
            .call(request, cookies, shutdown)
            .await
            .map_err(GoogleStartupError::Transport)?;
        if response.status != 200 {
            return Err(GoogleStartupError::HttpStatus(response.status));
        }
        Ok(response
            .candidates()
            .find_map(|(_, body)| decode(body.as_ref())))
    }

    fn commit_startup(
        &self,
        host: &mut super::ControlHost,
        events: Vec<Value>,
        previous_checkpoint: Option<&[u8]>,
        checkpoint: Option<&[u8]>,
        now: DateTime<Utc>,
    ) -> Result<(), GoogleStartupError> {
        let id = format!("google-startup:{}", uuid::Uuid::new_v4());
        let events = events
            .iter()
            .map(serde_json::to_vec)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| Error::Codec)?;
        let events: Vec<_> = events.iter().map(Vec::as_slice).collect();
        host.commit_provider(
            self.provider,
            &ProviderDelivery {
                id: &id,
                events: &events,
                previous_checkpoint,
                checkpoint,
                is_live: false,
            },
            now,
        )?;
        Ok(())
    }
}

struct Changes {
    user: bool,
    groups: Vec<(String, i64)>,
}

impl Changes {
    fn plan(directory: &Directory, cursor: Option<&Cursor>) -> Self {
        let Some(cursor) = cursor else {
            return Self {
                user: false,
                groups: Vec::new(),
            };
        };
        let position = cursor.position(Scope::User);
        let mut groups: Vec<_> = directory
            .groups
            .iter()
            .filter(|(id, revision)| cursor.position(Scope::Group(id)) < **revision)
            .map(|(id, &revision)| (id.clone(), revision))
            .collect();
        groups.sort_by_key(|group| core::cmp::Reverse(group.1));
        Self {
            user: position > 0 && position < directory.user,
            groups,
        }
    }
}

fn encode_cursor(cursor: &Cursor) -> Result<Vec<u8>, GoogleStartupError> {
    cursor
        .encode()
        .map_err(|_| GoogleStartupError::CheckpointCapacity)
}

pub(super) fn directory_request() -> Vec<u8> {
    proto::build(
        "PaginatedWorldRequest",
        [
            (1, WireValue::Message(build_header())),
            (
                2,
                WireValue::List(vec![WireValue::Message(proto::build(
                    "WorldSectionRequest",
                    [(1, WireValue::I32(999))],
                ))]),
            ),
            (5, WireValue::Bool(true)),
        ],
    )
    .encode_to_vec()
}

pub(super) fn directory_details(skipped: usize) -> Value {
    let error = (skipped > 0).then(|| json!({
        "type":"decoding","message":format!("{skipped} conversation summaries could not be read.")
    }));
    resource(
        "directoryDetails",
        if skipped == 0 { "ready" } else { "failed" },
        error,
    )
}

fn resource(resource: &str, phase: &str, error: Option<Value>) -> Value {
    let mut sync_status = json!({"resource":resource,"phase":phase});
    if let Some(error) = error {
        sync_status["error"] = error;
    }
    json!({"type":"resourceSyncChanged", "syncStatus":sync_status})
}
