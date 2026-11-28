mod content;
mod forward;

use super::{
    GoogleLiveError, GoogleLiveSession, GoogleMessageRead, message_address, message_read::group,
    own_forward::OwnForward, proto, recovery::build_header,
};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest, RpcResponse},
    pblite::Fields as WireFields,
    service_wire::host::{
        CommandDispatch, CommandOutcome, EndpointError, projection,
        provider::{fields::Fields, forward::ForwardAddress},
        records::equivalent,
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use tokio::sync::watch;

const RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum GoogleSubmitError {
    Session(GoogleLiveError),
    WrongProvider,
    Endpoint(EndpointError),
}

impl From<GoogleLiveError> for GoogleSubmitError {
    fn from(error: GoogleLiveError) -> Self {
        Self::Session(error)
    }
}

impl GoogleLiveSession<'_> {
    /// Execute one durable dispatch using the account owner's validated RPC
    /// client and custody. No database borrow crosses a provider request.
    pub async fn submit_command(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        mut dispatch: CommandDispatch,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Vec<u8>, GoogleSubmitError> {
        if !dispatch.belongs_to(self.provider) {
            return Err(GoogleSubmitError::WrongProvider);
        }
        #[cfg(feature = "service-runtime")]
        if let Some(read) = dispatch.pending_mutation.take() {
            return self
                .submit_scoped_mutation(api, cookies, shutdown, dispatch, read, clock)
                .await;
        }
        let command = self
            .host()?
            .take_command(&mut dispatch, self.provider, clock());
        #[cfg(feature = "service-runtime")]
        if let Some(command) = &command {
            if matches!(
                command.value()["type"].as_str(),
                Some("setStatus" | "setAvailability")
            ) {
                return self
                    .submit_own_status(api, cookies, shutdown, dispatch, command.value(), clock)
                    .await;
            }
        }
        let outcome = match command {
            Some(command) => {
                self.submit_taken(
                    api,
                    cookies,
                    shutdown,
                    &dispatch,
                    command.into_value(),
                    &mut clock,
                )
                .await?
            }
            None => CommandOutcome::NotSubmitted,
        };
        self.host()?
            .complete_command(dispatch, outcome)
            .map_err(GoogleSubmitError::Endpoint)
    }

    async fn submit_taken(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        dispatch: &CommandDispatch,
        command: Value,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<CommandOutcome, GoogleSubmitError> {
        let mut context = self.write_context(&command, clock())?;
        context
            .resolve_mentions(api, cookies, shutdown.clone(), self.xsrf_token)
            .await;
        let verified = if command["type"] == "sendMessage" {
            let Ok(source) = Fields::new(&command).and_then(ForwardAddress::from_command) else {
                return Ok(CommandOutcome::NotSubmitted);
            };
            if let Some(source) = source {
                match forward::verify(source, api, cookies, shutdown.clone(), self.xsrf_token).await
                {
                    Ok(verified) => Some(verified),
                    Err(outcome) => return Ok(outcome),
                }
            } else {
                None
            }
        } else {
            None
        };
        let Some(mut write) = Mutation::decode(&command, &context, verified) else {
            return Ok(CommandOutcome::NotSubmitted);
        };
        if let Err(outcome) = write
            .read_for_edit(
                api,
                cookies,
                shutdown.clone(),
                self.xsrf_token,
                &context.member,
            )
            .await
        {
            return Ok(outcome);
        }
        let own_forward = write.own_forward.take();
        #[cfg(feature = "service-runtime")]
        let saved_draft = if let Some(draft) = &dispatch.saved_draft {
            let mut session = super::labels::Requests {
                scope: self,
                api,
                cookies,
                shutdown: shutdown.clone(),
            };
            match draft
                .prepare(&mut session, dispatch.deadline(), &mut clock)
                .await
            {
                Ok(prepared) => Some(prepared),
                Err(outcome) => return Ok(outcome),
            }
        } else {
            None
        };
        #[cfg(feature = "service-runtime")]
        let linked_draft;
        {
            let mut host = self.host()?;
            if !host.command_can_submit(dispatch, self.provider, &command, clock()) {
                return Ok(CommandOutcome::NotSubmitted);
            }
            if let Some(forward) = &own_forward {
                let (_, binding) = host
                    .provider_binding(self.provider)
                    .map_err(GoogleLiveError::from)?;
                binding.own_forwards.remember(forward.clone());
            }
            #[cfg(feature = "service-runtime")]
            {
                linked_draft = saved_draft
                    .as_ref()
                    .and_then(|draft| draft.identity(&mut host))
                    .is_some_and(|id| write.attach_draft(id));
            }
        }
        let outcome = write
            .call(api, cookies, shutdown.clone(), self.xsrf_token)
            .await;
        if let Some(forward) =
            own_forward.filter(|_| matches!(outcome, CommandOutcome::NotSubmitted))
        {
            if let Ok((_, binding)) = self.host()?.provider_binding(self.provider) {
                binding.own_forwards.forget(&forward);
            }
        }
        #[cfg(feature = "service-runtime")]
        if let (CommandOutcome::Submitted, Some(saved_draft)) = (outcome, saved_draft) {
            let mut session = super::labels::Requests {
                scope: self,
                api,
                cookies,
                shutdown,
            };
            let consumed = linked_draft
                && saved_draft
                    .consumed(&mut session, dispatch.deadline(), clock())
                    .await;
            return Ok(CommandOutcome::SubmittedDraft(consumed));
        }
        Ok(outcome)
    }

    pub(super) fn write_context(
        &self,
        command: &Value,
        now: DateTime<Utc>,
    ) -> Result<WriteContext, GoogleLiveError> {
        let mut host = self.host()?;
        let (account, binding) = host.provider_binding(self.provider)?;
        let mut emails = BTreeMap::new();
        let mut missing = BTreeSet::new();
        if let Some(mentions) = command["mentions"].as_array() {
            let ids: BTreeSet<_> = mentions
                .iter()
                .filter(|mention| mention["target"]["type"] == "user")
                .filter_map(|mention| mention["target"]["id"].as_str().filter(|id| !id.is_empty()))
                .collect();
            binding
                .database
                .read(|storage| {
                    for id in ids {
                        let member = projection::account_member(storage, id)?;
                        let email = member
                            .as_ref()
                            .and_then(|member| member["email"].as_str())
                            .filter(|email| !email.is_empty());
                        match email {
                            Some(email) => {
                                emails.insert(id.into(), email.into());
                            }
                            None => {
                                missing.insert(id.into());
                            }
                        }
                    }
                    Ok(())
                })
                .map_err(|error| GoogleLiveError::Ingress(error.into()))?;
        }
        let mut uploads = BTreeMap::new();
        if let (Some(conversation), Some(attachments)) = (
            command["conversationID"].as_str(),
            command["attachments"].as_array(),
        ) {
            binding
                .database
                .read(|storage| {
                    for id in attachments
                        .iter()
                        .filter_map(|attachment| attachment["id"].as_str())
                    {
                        storage.uploaded_attachment(
                            id.as_bytes(),
                            conversation.as_bytes(),
                            super::super::seconds(now),
                            |bytes| {
                                if let Some(metadata) =
                                    super::attachment::stored_metadata(bytes, id)
                                {
                                    uploads.insert(id.into(), metadata);
                                }
                                Ok(())
                            },
                        )?;
                    }
                    Ok(())
                })
                .map_err(|error| GoogleLiveError::Ingress(error.into()))?;
        }
        Ok(WriteContext {
            member: account.self_id,
            emails,
            missing,
            uploads,
        })
    }
}

pub(super) struct WriteContext {
    member: String,
    emails: BTreeMap<String, String>,
    missing: BTreeSet<String>,
    uploads: BTreeMap<String, DynamicMessage>,
}

impl WriteContext {
    #[cfg(feature = "service-runtime")]
    pub(super) fn for_draft(body: Fields<'_>) -> Self {
        let missing = body
            .array("mentions")
            .unwrap_or_default()
            .iter()
            .filter_map(|value| {
                let target = Fields::new(value).ok()?.object("target").ok()?;
                (target.text("type").ok()? == "user").then_some(target.text("id").ok()?)
            })
            .map(String::from)
            .collect();
        Self {
            member: String::new(),
            emails: BTreeMap::new(),
            missing,
            uploads: BTreeMap::new(),
        }
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn draft_content(
        &self,
        body: Fields<'_>,
        conversation: &str,
    ) -> Option<(Vec<Wire>, Option<DynamicMessage>)> {
        let text = body.text("text").ok()?;
        let reference = if let Some(mut reply) = content::quote(body, conversation)? {
            Some(proto::build(
                "UnsentMessageReference",
                [
                    (1, reply.take_field_by_number(1)?),
                    (2, reply.take_field_by_number(2)?),
                    (15, Wire::I32(1)),
                ],
            ))
        } else {
            None
        };
        if text.is_empty() && reference.is_none() {
            return None;
        }
        if let Some(content) = body.value("content") {
            let content = Fields::new(content).ok()?;
            // The native account does not advertise custom emoji writes.
            if content.value("customEmoji").is_some()
                && !content.array("customEmoji").ok()?.is_empty()
            {
                return None;
            }
        }
        Some((content::draft_annotations(body, text, self)?, reference))
    }

    pub(super) async fn resolve_mentions(
        &mut self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        xsrf: Option<&str>,
    ) {
        if self.missing.is_empty() {
            return;
        }
        let body = super::member_lookup(self.missing.iter().map(String::as_str));
        let Ok(response) = api
            .call(
                RpcRequest {
                    method: "get_members",
                    body,
                    xsrf_token: xsrf,
                    maximum_response_bytes: RESPONSE_BYTES,
                },
                cookies,
                shutdown,
            )
            .await
        else {
            return;
        };
        if response.status != 200 {
            return;
        }
        let profiles = response.candidates().find_map(|(_, bytes)| {
            proto::fields(proto::decode("GetMembersResponse", &bytes).ok()?).ok()
        });
        let Some(profiles) = profiles else {
            return;
        };
        let fields = WireFields::new(&profiles);
        let members = fields.repeated(1);
        let profiles = fields.repeated(2);
        for member in members
            .into_iter()
            .chain(profiles.iter().filter_map(|profile| profile.nested(2)))
        {
            let Some(user) = member.nested(1) else {
                continue;
            };
            if let Some(id) = user
                .nested(1)
                .and_then(|id| id.text(1))
                .filter(|id| self.missing.contains(*id))
            {
                if let Some(email) = user.text(4).filter(|email| !email.is_empty()) {
                    self.emails.insert(id.into(), email.into());
                }
            }
        }
    }
}

struct EditTarget {
    conversation: String,
    thread: String,
    id: String,
}

struct Mutation {
    method: &'static str,
    response: &'static str,
    body: DynamicMessage,
    edit: Option<EditTarget>,
    own_forward: Option<OwnForward>,
}

impl Mutation {
    #[cfg(feature = "service-runtime")]
    fn attach_draft(&mut self, id: DynamicMessage) -> bool {
        let field = match self.method {
            "create_topic" => 9,
            "create_message" => 7,
            _ => return false,
        };
        let Some(Wire::Message(mut info)) = self.body.take_field_by_number(field) else {
            return false;
        };
        info.set_field_by_number(5, Wire::Message(id));
        self.body.set_field_by_number(field, Wire::Message(info));
        true
    }

    fn decode(
        command: &Value,
        context: &WriteContext,
        forward: Option<forward::VerifiedForward>,
    ) -> Option<Self> {
        let fields = Fields::new(command).ok()?;
        let kind = fields.text("type").ok()?;
        let conversation = fields.text("conversationID").ok()?;
        let thread = fields
            .optional_text("threadID")
            .ok()?
            .filter(|id| !id.is_empty());
        if kind == "sendMessage" {
            return Self::send(fields, conversation, thread, context, forward);
        }

        let thread = thread?;
        let id = fields
            .text(if kind == "setReaction" {
                "messageID"
            } else {
                "id"
            })
            .ok()?;
        let mut values = vec![
            (1, Wire::Message(identifier(conversation, thread, id)?)),
            (100, Wire::Message(build_header())),
        ];
        let mut edit = None;
        let (method, request, response) = match kind {
            "editMessage" => {
                let text = fields.text("text").ok()?.trim();
                if text.is_empty() {
                    return None;
                }
                let text = fields.text("text").ok()?;
                values.extend([
                    (2, Wire::String(text.into())),
                    (
                        3,
                        Wire::List(content::annotations(fields, text, context, false)?),
                    ),
                    (5, Wire::Message(message_info(None))),
                ]);
                edit = Some(EditTarget {
                    conversation: conversation.into(),
                    thread: thread.into(),
                    id: id.into(),
                });
                ("edit_message", "EditMessageRequest", "EditMessageResponse")
            }
            "deleteMessage" => (
                "delete_message",
                "DeleteMessageRequest",
                "DeleteMessageResponse",
            ),
            "setReaction" => {
                let emoji = if let Some(custom) = fields.value("customEmoji") {
                    let id = Fields::new(custom).ok()?.text("id").ok()?.nonempty()?;
                    Wire::Message(proto::build(
                        "Emoji",
                        [(
                            2,
                            Wire::Message(proto::build(
                                "CustomEmoji",
                                [(1, Wire::String(id.into()))],
                            )),
                        )],
                    ))
                } else {
                    let emoji = fields.text("emoji").ok()?.nonempty()?;
                    Wire::Message(proto::build("Emoji", [(1, Wire::String(emoji.into()))]))
                };
                values.extend([
                    (2, emoji),
                    (
                        3,
                        Wire::EnumNumber(if fields.boolean("add").ok()?? { 1 } else { 2 }),
                    ),
                ]);
                (
                    "update_reaction",
                    "UpdateReactionRequest",
                    "UpdateReactionResponse",
                )
            }
            _ => return None,
        };
        Some(Self {
            method,
            response,
            body: proto::build(request, values),
            edit,
            own_forward: None,
        })
    }

    fn send(
        fields: Fields<'_>,
        conversation: &str,
        thread: Option<&str>,
        context: &WriteContext,
        forward: Option<forward::VerifiedForward>,
    ) -> Option<Self> {
        let text = fields.text("text").ok()?;
        let local = fields.optional_text("localID").ok()?.map_or_else(
            || format!("gchat%{}", (uuid::Uuid::new_v4().as_u128() >> 64) as u64),
            String::from,
        );
        let (reference, own_forward) = match forward {
            Some(forward) => (
                Some(forward.target),
                forward.snapshot.map(|snapshot| OwnForward {
                    destination: conversation.into(),
                    thread: thread.map(String::from),
                    local_id: local.clone(),
                    snapshot: Arc::new(snapshot),
                }),
            ),
            None => (content::quote(fields, conversation)?, None),
        };
        let header = reference_header(reference.as_ref());
        let mut values = vec![
            (2, Wire::String(text.into())),
            (
                3,
                Wire::List(content::annotations(fields, text, context, true)?),
            ),
            (4, Wire::String(local)),
            (100, Wire::Message(header)),
        ];
        let (method, request, response) = if let Some(thread) = thread {
            values.extend([
                (1, Wire::Message(parent(conversation, thread)?)),
                (7, Wire::Message(message_info(reference))),
            ]);
            (
                "create_message",
                "CreateMessageRequest",
                "CreateMessageResponse",
            )
        } else {
            values.extend([
                (5, Wire::Message(group_id(conversation)?)),
                (8, Wire::Bool(true)),
                (9, Wire::Message(message_info(reference))),
            ]);
            ("create_topic", "CreateTopicRequest", "CreateTopicResponse")
        };
        Some(Self {
            method,
            response,
            body: proto::build(request, values),
            edit: None,
            own_forward,
        })
    }

    async fn read_for_edit(
        &mut self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        xsrf: Option<&str>,
        member: &str,
    ) -> Result<(), CommandOutcome> {
        let Some(edit) = self.edit.take() else {
            return Ok(());
        };
        let read = GoogleMessageRead::message(&edit.conversation, &edit.thread, &edit.id)
            .map_err(|_| CommandOutcome::NotSubmitted)?;
        let response = api
            .call(
                RpcRequest {
                    method: read.method(),
                    body: read.request_body(GoogleMessageRead::CLIENT_VERSION),
                    xsrf_token: xsrf,
                    maximum_response_bytes: RESPONSE_BYTES,
                },
                cookies,
                shutdown,
            )
            .await
            .map_err(|_| CommandOutcome::NotSubmitted)?;
        if response.status == 401 {
            return Err(CommandOutcome::AuthenticationLost);
        }
        if response.status != 200 {
            return Err(CommandOutcome::NotSubmitted);
        }
        let reference = response
            .candidates()
            .find_map(|(_, bytes)| edit.reference(&bytes, member))
            .ok_or(CommandOutcome::NotSubmitted)?;
        let header = reference_header(reference.as_ref());
        self.body.set_field_by_number(100, Wire::Message(header));
        self.body
            .set_field_by_number(5, Wire::Message(message_info(reference)));
        Ok(())
    }

    async fn call(
        self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        xsrf: Option<&str>,
    ) -> CommandOutcome {
        let response = api
            .call(
                RpcRequest {
                    method: self.method,
                    body: self.body.encode_to_vec(),
                    xsrf_token: xsrf,
                    maximum_response_bytes: RESPONSE_BYTES,
                },
                cookies,
                shutdown,
            )
            .await;
        match response {
            Err(error) if error.definitely_not_sent() => CommandOutcome::NotSubmitted,
            Ok(response) if response.status == 401 => CommandOutcome::AuthenticationLost,
            Ok(response) if response.status == 200 && self.accepted(&response) => {
                CommandOutcome::Submitted
            }
            _ => CommandOutcome::Indeterminate,
        }
    }

    fn accepted(&self, response: &RpcResponse) -> bool {
        let creating = matches!(self.method, "create_topic" | "create_message");
        response.candidates().any(|(_, bytes)| {
            if bytes.is_empty() {
                return false;
            }
            let Ok(decoded) = proto::decode(self.response, &bytes) else {
                return false;
            };
            if !creating {
                return true;
            }
            proto::fields(decoded).ok().is_some_and(|field| {
                WireFields::new(&field)
                    .nested(1)
                    .and_then(|message| message.nested(1))
                    .and_then(|address| address.text(2))
                    .is_some_and(|id| !id.is_empty())
            })
        })
    }
}

pub(super) fn reference_header(reference: Option<&DynamicMessage>) -> DynamicMessage {
    let mut header = build_header();
    if reference
        .is_some_and(|target| target.get_field_by_number(4).as_deref() == Some(&Wire::I32(2)))
    {
        header.set_field_by_number(
            5,
            Wire::Message(proto::build(
                "ClientFeatureCapabilities",
                [(53, Wire::EnumNumber(2))],
            )),
        );
    }
    header
}

impl EditTarget {
    fn reference(&self, bytes: &[u8], member: &str) -> Option<Option<DynamicMessage>> {
        let mut response = proto::decode("GetMessageResponse", bytes).ok()?;
        let Wire::Message(mut original) = response.take_field_by_number(1)? else {
            return None;
        };
        let typed = proto::fields(original.clone()).ok()?;
        let original_fields = WireFields::new(&typed);
        let address = original_fields.nested(1)?;
        let (id, conversation, thread) = message_address(&address)?;
        let author = original_fields.nested(2)?.nested(1)?.text(1)?;
        if !equivalent(id, &self.id)
            || !equivalent(&conversation, &self.conversation)
            || !equivalent(thread, &self.thread)
            || !equivalent(author, member)
            || original_fields.integer(8).unwrap_or(0) != 0
            || original_fields.integer(28) == Some(2)
        {
            return None;
        }
        let Some(Wire::Message(mut reply)) = original.take_field_by_number(37) else {
            return (!original_fields
                .repeated(11)
                .iter()
                .any(|annotation| annotation.integer(1) == Some(28)))
            .then_some(None);
        };
        let mut values = Vec::new();
        let Wire::Message(id) = reply.take_field_by_number(1)? else {
            return None;
        };
        message_address(&WireFields::new(&proto::fields(id.clone()).ok()?))?;
        let time = reply.take_field_by_number(2)?;
        if !matches!(time, Wire::I64(n) if n > 0) {
            return None;
        }
        values.extend([(1, Wire::Message(id)), (2, time)]);
        if let Some(kind) = reply.take_field_by_number(15) {
            if !matches!(kind, Wire::I32(0..=2)) {
                return None;
            }
            values.push((4, kind));
        }
        Some(Some(proto::build("SendReplyTarget", values)))
    }
}

pub(super) fn group_id(conversation: &str) -> Option<DynamicMessage> {
    let (field, name, id) = group(conversation)?;
    Some(proto::build(
        "GroupId",
        [(
            field,
            Wire::Message(proto::build(name, [(1, Wire::String(id.into()))])),
        )],
    ))
}

pub(super) fn topic_id(conversation: &str, thread: &str) -> Option<DynamicMessage> {
    Some(proto::build(
        "TopicId",
        [
            (2, Wire::String(thread.nonempty()?.into())),
            (3, Wire::Message(group_id(conversation)?)),
        ],
    ))
}

pub(super) fn parent(conversation: &str, thread: &str) -> Option<DynamicMessage> {
    Some(proto::build(
        "MessageParentId",
        [(4, Wire::Message(topic_id(conversation, thread)?))],
    ))
}

fn identifier(conversation: &str, thread: &str, id: &str) -> Option<DynamicMessage> {
    Some(proto::build(
        "MessageId",
        [
            (1, Wire::Message(parent(conversation, thread)?)),
            (2, Wire::String(id.nonempty()?.into())),
        ],
    ))
}

pub(super) fn message_info(quote: Option<DynamicMessage>) -> DynamicMessage {
    proto::build(
        "MessageInfo",
        [(1, Wire::Bool(true))]
            .into_iter()
            .chain(quote.map(|quote| (3, Wire::Message(quote)))),
    )
}

#[cfg(feature = "service-runtime")]
impl WriteContext {
    pub(super) fn scheduled_annotations(&self, command: Fields<'_>) -> Option<Vec<Wire>> {
        let text = command.text("text").ok()?;
        content::valid_mentions(command, text)?;
        if let Some(content) = command.value("content") {
            let content = Fields::new(content).ok()?;
            if content.value("customEmoji").is_some()
                && !content.array("customEmoji").ok()?.is_empty()
            {
                return None;
            }
        }
        let mut annotations = content::annotations(command, text, self, true)?;
        annotations.sort_by_key(|value| match value {
            Wire::Message(value) => match value.get_field_by_number(1).as_deref() {
                Some(Wire::EnumNumber(8)) => 0,
                Some(Wire::EnumNumber(25)) => 1,
                Some(Wire::EnumNumber(6)) => 2,
                _ => 3,
            },
            _ => 3,
        });
        Some(annotations)
    }

    pub(super) fn scheduled_quote(
        command: Fields<'_>,
        conversation: &str,
    ) -> Option<Option<DynamicMessage>> {
        content::quote(command, conversation)
    }
}

#[cfg(feature = "service-runtime")]
pub(super) async fn scheduled_forward<C: CookieStore>(
    session: &mut super::labels::Requests<'_, '_, C>,
    source: ForwardAddress<'_>,
) -> Option<DynamicMessage> {
    forward::verify(
        source,
        session.api,
        session.cookies,
        session.shutdown.clone(),
        session.scope.xsrf_token,
    )
    .await
    .ok()
    .map(|forward| forward.target)
}

trait Nonempty {
    fn nonempty(&self) -> Option<&str>;
}
impl Nonempty for str {
    fn nonempty(&self) -> Option<&str> {
        (!self.is_empty()).then_some(self)
    }
}
