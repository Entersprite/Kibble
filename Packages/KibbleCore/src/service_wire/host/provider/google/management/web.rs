use super::super::{labels::Requests, message_read::group, proto};
use crate::{
    channel_http::{BatchRequest, CookieStore, batch_answer},
    pblite::Fields,
    service_wire::{OperationFailure, host::provider_failure},
};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};

pub(super) struct WebGroup<'a> {
    id: &'a str,
    raw: &'a str,
    kind: i32,
}

impl<'a> WebGroup<'a> {
    pub fn new(id: &'a str) -> Result<Self, OperationFailure> {
        let (field, _, raw) = group(id).ok_or_else(super::invalid)?;
        Ok(Self {
            id,
            raw,
            kind: if field == 1 { 2 } else { 5 },
        })
    }

    pub fn payload(&self) -> Value {
        json!([self.id, self.raw, self.kind])
    }

    pub fn matches(&self, fields: &Fields<'_, '_>) -> bool {
        fields
            .values(1)
            .map(|value| value.text())
            .eq([Some(self.id)])
            && fields
                .values(2)
                .map(|value| value.text())
                .eq([Some(self.raw)])
            && fields
                .values(3)
                .map(|value| value.number())
                .eq([Some(i64::from(self.kind))])
    }

    pub fn proto(&self) -> DynamicMessage {
        proto::build(
            "WebGroupReference",
            [
                (1, Wire::String(self.id.into())),
                (2, Wire::String(self.raw.into())),
                (3, Wire::I32(self.kind)),
            ],
        )
    }
}

pub(super) async fn call(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    rpc: &str,
    payload: Value,
) -> Result<std::vec::Vec<Value>, OperationFailure> {
    let response = requests
        .api
        .call_batch(
            BatchRequest {
                rpc,
                source: "/app",
                payload,
            },
            requests.cookies,
            requests.shutdown.clone(),
        )
        .await
        .map_err(|_| provider_failure())?;
    if response.status != 200 {
        return Err(provider_failure());
    }
    batch_answer(&response.body, rpc).ok_or_else(super::wire::decoding)
}
