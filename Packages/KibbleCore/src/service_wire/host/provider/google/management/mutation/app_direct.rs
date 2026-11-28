use super::super::super::{
    conversation_id,
    labels::{Requests, failure},
    proto,
    writes::group_id,
};
use super::super::{
    apps, mapping, scope_retired,
    wire::{Group, decoding},
};
use super::{ConversationWrite, direct, membership_update, overloaded, updated, wire::with_header};
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service::Failure,
    service_wire::{
        OperationFailure,
        host::{
            projection,
            provider::{commands::storage_failure, query::unchanged_since},
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
    },
    storage::Error,
};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{collections::BTreeSet, string::String, vec::Vec};

impl ConversationWrite {
    pub(super) async fn open_app_direct(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        source: &str,
        app: &str,
        group: &DynamicMessage,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let baseline = self.snapshot(requests.scope, source)?;
        let before = requests
            .group_view(
                group,
                source,
                &self.viewer,
                baseline.row.clone(),
                baseline.discovered,
            )
            .await?;
        apps::require_joined(&before)?;
        let installed = apps::installed_ids(requests, group, source).await?;
        if !installed.iter().any(|candidate| equivalent(candidate, app)) {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let members = BTreeSet::from([identity(&self.viewer), identity(app)]);
        if !caller_present() {
            return Err(overloaded());
        }
        self.claim(requests.scope, |storage| {
            baseline.unchanged(storage, source, &members)
        })?;

        let (id, metadata) = create(requests, app).await?;
        let group = group_id(&id).ok_or_else(decoding)?;
        let lane = {
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            let runtime = self
                .binding(&mut host)?
                .runtime
                .as_mut()
                .ok_or_else(overloaded)?;
            runtime.mutation_lanes.lane(&id, None)
        };
        let _lane = lane.lock().await;
        let target = self.snapshot(requests.scope, &id)?;
        let mut conversation = mapping::conversation(&metadata, &id, target.row, now());
        conversation["id"] = json!(id);
        conversation["kind"] = json!("appDirectMessage");
        conversation["members"] = json!([self.viewer, app]);
        let current = |storage: &crate::storage::Storage<'_>| {
            Ok::<_, Error>(
                direct::unchanged(storage, &baseline.cursor, &conversation)?
                    && unchanged_since(storage, &baseline.cursor, |event| {
                        scope_retired(event, source)
                            || membership_update(event, source, baseline.row.as_ref())
                    })?,
            )
        };
        {
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            if !self
                .binding(&mut host)?
                .database
                .read(current)
                .map_err(storage_failure)?
            {
                return Err(failure("operationUnknown"));
            }
        }
        let mut recipient = apps::resolved(requests, &group, &id).await?;
        if !matches!(recipient.as_slice(), [row] if row.member["id"].as_str()
            .is_some_and(|member| equivalent(member, app)))
        {
            return Err(decoding());
        }
        let member = recipient.pop().ok_or_else(decoding)?.member;
        let confirmed = requests
            .confirm_visibility(group, &id, &self.viewer)
            .await?;
        let mut host = requests.scope.host().map_err(|_| overloaded())?;
        let retained = self
            .binding(&mut host)?
            .database
            .read(|storage| {
                if !current(storage)? {
                    return Err(Error::Conflict);
                }
                projection::conversation_history_cutoff(storage, &id)
            })
            .map_err(storage_failure)?;
        direct::retain_cutoff(&mut conversation, retained, confirmed);
        let events = [
            json!({"type":"membersResolved","members":[member]}),
            updated(&conversation),
        ];
        self.commit_events(&mut host, conversation, &events, true)
    }
}

async fn create(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    app: &str,
) -> Result<(String, Group), OperationFailure> {
    let (response, raw) = requests
        .call_bytes(
            "create_bot_dm",
            "CreateDmResponse",
            with_header(
                "CreateBotDmRequest",
                [(1, Wire::Message(apps::bot_user(app)))],
            )
            .encode_to_vec(),
            false,
        )
        .await?;
    let response = proto::fields(response).map_err(|_| decoding())?;
    let encoded_group = proto::repeated_parts(&raw, 1)
        .map_err(|_| decoding())?
        .concat();
    let dm = Fields::new(&response).nested(1).ok_or_else(decoding)?;
    let id = dm
        .nested(1)
        .and_then(|group| conversation_id(&group))
        .filter(|id| id.starts_with("dm/") && id.len() <= 1024)
        .ok_or_else(decoding)?;
    if dm
        .nested(12)
        .is_some_and(|state| state.boolean(15) == Some(true) || state.integer(16) == Some(3))
    {
        return Err(refusal(Failure::NotAuthorized));
    }
    let metadata = Group {
        response,
        encoded_group,
        encoded_audiences: Vec::new(),
        state: 2,
    };
    if metadata.kind() != 2 {
        return Err(decoding());
    }
    Ok((id, metadata))
}
