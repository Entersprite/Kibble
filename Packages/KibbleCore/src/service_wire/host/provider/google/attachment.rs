use super::{
    GoogleLiveError, GoogleLiveSession, conversation_id, directory::Directory, message_read::group,
    proto, recovery::build_header, startup::directory_request, writes::group_id,
};
use crate::{
    channel_http::{
        CookieStore, GoogleRpc, RpcError, RpcRequest, RpcResponse, UploadError,
        upload::{UploadBody, UploadRequest},
    },
    pblite::Fields,
    service_wire::host::{
        EndpointError, UploadAdmission, UploadDispatch,
        projection::has_conversation,
        provider_failure,
        records::equivalent,
        upload::{UploadStage, attachment_failure},
    },
    storage::{Error, Storage},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{
    boxed::Box,
    fs::File,
    string::String,
    sync::{Arc, atomic::Ordering},
    vec,
    vec::Vec,
};
use tokio::sync::watch;

pub(in crate::service_wire::host) const MAXIMUM_BYTES: u64 = 128 * 1024 * 1024;
const MEMBERSHIP_REPLY_BYTES: usize = 16 * 1024 * 1024;
const REFERENCE_LIFETIME: f64 = 86_400.0;
const UPLOAD_METADATA_KEY: &str = "_googleUploadMetadata";

/// A completed, host-owned spool file. The transfer owner must hold the
/// sender's scoped finalization permit until this call returns.
pub struct GoogleStagedUpload<'a> {
    pub conversation: &'a str,
    pub file: File,
    pub byte_size: u64,
    pub name: &'a str,
    pub content_type: &'a str,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GoogleAttachmentError {
    InvalidUpload,
    NotAuthorized,
    MembershipFailed(RpcError),
    MembershipRejected(u16),
    InvalidMetadata,
    Session(GoogleLiveError),
    Upload(UploadError),
    Storage(Error),
}

impl From<GoogleLiveError> for GoogleAttachmentError {
    fn from(error: GoogleLiveError) -> Self {
        Self::Session(error)
    }
}

impl From<UploadError> for GoogleAttachmentError {
    fn from(error: UploadError) -> Self {
        Self::Upload(error)
    }
}

impl From<Error> for GoogleAttachmentError {
    fn from(error: Error) -> Self {
        Self::Storage(error)
    }
}

impl GoogleLiveSession<'_> {
    /// Verify membership before granting a scoped reservation to the peer.
    pub async fn admit_upload(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        job: Box<UploadAdmission>,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Vec<u8>, EndpointError> {
        if !job.belongs_to(self.provider) {
            return Err(EndpointError::Refused(
                crate::service::Failure::NotAuthorized,
            ));
        }
        let membership = self
            .prove_upload_membership(api, cookies, shutdown, job.conversation(), clock())
            .await
            .map(|_| ())
            .map_err(attachment_failure);
        self.host()
            .map_err(|_| EndpointError::Storage)?
            .finish_upload_admission(self.provider, *job, membership, clock())
    }

    /// Drive an admitted upload using the account's credential owner and
    /// commit its receipt and reusable attachment together.
    pub async fn run_upload(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        job: Box<UploadDispatch>,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Vec<u8>, EndpointError> {
        let mut job = *job;
        if !job.belongs_to(self.provider) {
            return Err(EndpointError::Refused(
                crate::service::Failure::NotAuthorized,
            ));
        }
        let initial = self
            .host()
            .map_err(|_| EndpointError::Storage)?
            .check_upload_job(self.provider, &job, clock());
        if let Err(error) = initial {
            return self
                .host()
                .map_err(|_| EndpointError::Storage)?
                .finish_upload(
                    self.provider,
                    job,
                    Err(error),
                    UploadStage::Unreserved,
                    clock(),
                );
        }
        let staged = GoogleStagedUpload {
            conversation: &job.conversation,
            file: job.file.take().ok_or(EndpointError::Storage)?,
            byte_size: job.metadata.bytes,
            name: &job.metadata.name,
            content_type: &job.metadata.content_type,
            width: job.metadata.width,
            height: job.metadata.height,
        };
        let progress = Arc::clone(&job.progress);
        let maximum = job.metadata.bytes;
        let mut stage = UploadStage::Unreserved;
        let mut refused = None;
        let result = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopped| *stopped) => Err(GoogleAttachmentError::Upload(UploadError::Cancelled)),
            result = self.request_upload(
                UploadExchange { api, shutdown: job.shutdown.clone() }, cookies, staged,
                move |count| { progress.fetch_max(count.min(maximum), Ordering::Relaxed); },
                &mut clock,
                |step, now| {
                    let checked = self.host().map_err(|_| provider_failure()).and_then(|mut host| match step {
                        UploadStep::Start => host.mark_upload_dispatch(self.provider, &job, now),
                        UploadStep::Body => host.check_upload_job(self.provider, &job, now),
                    });
                    match checked {
                        Ok(()) => {
                            stage = match step {
                                UploadStep::Start => UploadStage::Reserved,
                                UploadStep::Body => UploadStage::Submitted,
                            };
                            Ok(())
                        }
                        Err(error) => {
                            refused = Some(error);
                            Err(GoogleAttachmentError::NotAuthorized)
                        }
                    }
                },
            ) => result,
        };
        let result = result.map_err(|error| refused.unwrap_or_else(|| attachment_failure(error)));
        self.host()
            .map_err(|_| EndpointError::Storage)?
            .finish_upload(self.provider, job, result, stage, clock())
    }

    /// The API client and custody belong to this service account. The caller
    /// returns the attachment to the transfer owner after this method commits it.
    pub async fn upload_attachment(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        staged: GoogleStagedUpload<'_>,
        progress: impl FnMut(u64) + Send + 'static,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Value, GoogleAttachmentError> {
        let conversation = staged.conversation;
        let received = self
            .request_upload(
                UploadExchange { api, shutdown },
                cookies,
                staged,
                progress,
                &mut clock,
                |_, _| Ok(()),
            )
            .await?;
        let now = super::super::seconds(clock());
        let mut host = self.host()?;
        let (account, binding) = host
            .provider_binding(self.provider)
            .map_err(GoogleLiveError::from)?;
        if !received.matches_member(&account.self_id) {
            return Err(GoogleAttachmentError::NotAuthorized);
        }
        let committed = binding.database.write(|storage| {
            if !has_conversation(storage, conversation)? {
                return Ok(false);
            }
            received.remember(storage, conversation, now)?;
            Ok(true)
        })?;
        if !committed {
            return Err(GoogleAttachmentError::NotAuthorized);
        }
        Ok(received.value)
    }

    async fn request_upload(
        &self,
        exchange: UploadExchange<'_>,
        cookies: &mut impl CookieStore,
        staged: GoogleStagedUpload<'_>,
        progress: impl FnMut(u64) + Send + 'static,
        mut clock: impl FnMut() -> DateTime<Utc>,
        mut fence: impl FnMut(UploadStep, DateTime<Utc>) -> Result<(), GoogleAttachmentError>,
    ) -> Result<ReceivedUpload, GoogleAttachmentError> {
        let (_, _, raw_group) =
            group(staged.conversation).ok_or(GoogleAttachmentError::InvalidUpload)?;
        if staged.byte_size > MAXIMUM_BYTES
            || !(1..=1024).contains(&staged.name.len())
            || !(1..=256).contains(&staged.content_type.len())
            || staged.content_type.chars().any(char::is_control)
            || [staged.width, staged.height]
                .iter()
                .flatten()
                .any(|value| !(1..=100_000).contains(value))
        {
            return Err(GoogleAttachmentError::InvalidUpload);
        }
        let metadata = LocalMetadata {
            name: staged.name,
            content_type: staged.content_type,
            byte_size: staged.byte_size,
            width: staged.width,
            height: staged.height,
        };
        let UploadExchange { api, shutdown } = exchange;
        let body = UploadBody::open(staged.file, staged.byte_size).await?;
        let member = self
            .prove_upload_membership(api, cookies, shutdown.clone(), staged.conversation, clock())
            .await?;
        fence(UploadStep::Start, clock())?;
        let pending = api
            .start_upload(
                UploadRequest {
                    group: raw_group,
                    name: metadata.name,
                    content_type: metadata.content_type,
                    length: metadata.byte_size,
                    xsrf: self.xsrf_token,
                },
                cookies,
                shutdown.clone(),
            )
            .await?;
        self.check_upload_owner(staged.conversation, &member)?;
        fence(UploadStep::Body, clock())?;
        let response = api
            .finalize_upload(
                pending,
                body,
                self.xsrf_token,
                cookies,
                shutdown.clone(),
                progress,
            )
            .await?;
        if *shutdown.borrow() || shutdown.has_changed().is_err() {
            return Err(UploadError::Cancelled.into());
        }
        let (attachment, raw) = metadata
            .complete(&response)
            .ok_or(GoogleAttachmentError::InvalidMetadata)?;
        let mut stored = attachment.clone();
        stored[UPLOAD_METADATA_KEY] = Value::String(STANDARD.encode(raw));
        let document = serde_json::to_vec(&stored).map_err(|_| Error::Codec)?;
        Ok(ReceivedUpload {
            value: attachment,
            document,
            member,
        })
    }

    async fn prove_upload_membership(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        conversation: &str,
        now: DateTime<Utc>,
    ) -> Result<String, GoogleAttachmentError> {
        let (variant, _, _) = group(conversation).ok_or(GoogleAttachmentError::InvalidUpload)?;
        let member = self.upload_owner(conversation)?;
        Membership {
            conversation,
            member: &member,
            direct: variant == 3,
        }
        .prove(api, cookies, shutdown, self.xsrf_token, now)
        .await?;
        self.check_upload_owner(conversation, &member)?;
        Ok(member)
    }

    fn upload_owner(&self, conversation: &str) -> Result<String, GoogleAttachmentError> {
        let mut host = self.host()?;
        let (account, binding) = host
            .provider_binding(self.provider)
            .map_err(GoogleLiveError::from)?;
        if !binding
            .database
            .read(|storage| has_conversation(storage, conversation))?
        {
            return Err(GoogleAttachmentError::NotAuthorized);
        }
        Ok(account.self_id)
    }

    fn check_upload_owner(
        &self,
        conversation: &str,
        member: &str,
    ) -> Result<(), GoogleAttachmentError> {
        if equivalent(&self.upload_owner(conversation)?, member) {
            Ok(())
        } else {
            Err(GoogleAttachmentError::NotAuthorized)
        }
    }
}

struct UploadExchange<'a> {
    api: &'a GoogleRpc,
    shutdown: watch::Receiver<bool>,
}

enum UploadStep {
    Start,
    Body,
}

pub(in crate::service_wire::host) struct ReceivedUpload {
    pub value: Value,
    document: Vec<u8>,
    member: String,
}

impl ReceivedUpload {
    pub fn matches_member(&self, member: &str) -> bool {
        equivalent(&self.member, member)
    }

    pub fn remember(
        &self,
        storage: &mut Storage<'_>,
        conversation: &str,
        now: f64,
    ) -> Result<(), Error> {
        let id = self.value["id"].as_str().ok_or(Error::Codec)?;
        storage.remember_upload(
            id.as_bytes(),
            conversation.as_bytes(),
            &self.document,
            now,
            now + REFERENCE_LIFETIME,
        )
    }
}

struct Membership<'a> {
    conversation: &'a str,
    member: &'a str,
    direct: bool,
}

impl Membership<'_> {
    async fn prove(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        xsrf: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(), GoogleAttachmentError> {
        let (method, body) = if self.direct {
            ("paginated_world", directory_request())
        } else {
            (
                "get_membership",
                self.request().ok_or(GoogleAttachmentError::InvalidUpload)?,
            )
        };
        let response = api
            .call(
                RpcRequest {
                    method,
                    body,
                    xsrf_token: xsrf,
                    maximum_response_bytes: MEMBERSHIP_REPLY_BYTES,
                },
                cookies,
                shutdown,
            )
            .await
            .map_err(GoogleAttachmentError::MembershipFailed)?;
        if response.status != 200 {
            return Err(GoogleAttachmentError::MembershipRejected(response.status));
        }
        let joined = response.candidates().find_map(|(_, body)| {
            if self.direct {
                Some(Directory::decode(&body, now)?.direct_member(self.conversation, self.member))
            } else {
                self.joined_space(&body)
            }
        });
        if joined == Some(true) {
            Ok(())
        } else {
            Err(GoogleAttachmentError::NotAuthorized)
        }
    }

    fn request(&self) -> Option<Vec<u8>> {
        let user = proto::build("UserId", [(1, Wire::String(self.member.into()))]);
        let member = proto::build("MemberId", [(1, Wire::Message(user))]);
        let scoped = proto::build(
            "MembershipId",
            [
                (1, Wire::Message(member)),
                (3, Wire::Message(group_id(self.conversation)?)),
            ],
        );
        Some(
            proto::build(
                "GetMembershipRequest",
                [
                    (2, Wire::List(vec![Wire::Message(scoped)])),
                    (100, Wire::Message(build_header())),
                ],
            )
            .encode_to_vec(),
        )
    }

    fn joined_space(&self, bytes: &[u8]) -> Option<bool> {
        let typed = proto::fields(proto::decode("GetMembershipResponse", bytes).ok()?).ok()?;
        let rows = Fields::new(&typed).repeated(2);
        let [row] = rows.as_slice() else {
            return None;
        };
        let state = row.integer(3)?;
        if let Some(id) = row.nested(1) {
            if let Some(member) = id.nested(1) {
                let member = member.nested(1)?.text(1)?;
                if !equivalent(member, self.member) {
                    return Some(false);
                }
            }
            if let Some(group) = id.nested(3) {
                if !conversation_id(&group).is_some_and(|id| equivalent(&id, self.conversation)) {
                    return Some(false);
                }
            }
            if let Some(space) = id.nested(2) {
                if !self
                    .conversation
                    .strip_prefix("space/")
                    .zip(space.text(1))
                    .is_some_and(|(expected, observed)| equivalent(expected, observed))
                {
                    return Some(false);
                }
            }
        }
        Some(state == 2)
    }
}

struct LocalMetadata<'a> {
    name: &'a str,
    content_type: &'a str,
    byte_size: u64,
    width: Option<u32>,
    height: Option<u32>,
}

impl LocalMetadata<'_> {
    fn complete(&self, response: &RpcResponse) -> Option<(Value, Vec<u8>)> {
        response.candidates().find_map(|(_, bytes)| {
            let typed = proto::fields(proto::decode("UploadMetadata", &bytes).ok()?).ok()?;
            let fields = Fields::new(&typed);
            let id = fields.text(1).filter(|id| !id.is_empty())?;
            let measured = fields.nested(5).and_then(|dimensions| {
                let width = u32::try_from(dimensions.integer(1)?).ok()?;
                let height = u32::try_from(dimensions.integer(2)?).ok()?;
                (width > 0 && height > 0).then_some((width, height))
            });
            let (width, height) = measured.map_or((self.width, self.height), |(width, height)| (Some(width), Some(height)));
            let mut attachment = json!({
                "id":id, "name":fields.text(3).filter(|name| !name.is_empty()).unwrap_or(self.name),
                "contentType":fields.text(4).filter(|kind| !kind.is_empty()).unwrap_or(self.content_type), "byteSize":self.byte_size,
            });
            if let Some(width) = width { attachment["width"] = json!(width); }
            if let Some(height) = height { attachment["height"] = json!(height); }
            Some((attachment, bytes.into_owned()))
        })
    }
}

pub(super) fn stored_metadata(bytes: &[u8], expected: &str) -> Option<DynamicMessage> {
    let attachment: Value = serde_json::from_slice(bytes).ok()?;
    let raw = STANDARD
        .decode(attachment[UPLOAD_METADATA_KEY].as_str()?)
        .ok()?;
    let message = proto::decode("UploadMetadata", &raw).ok()?;
    matches!(message.get_field_by_number(1).as_deref(), Some(Wire::String(token)) if token == expected).then_some(message)
}
