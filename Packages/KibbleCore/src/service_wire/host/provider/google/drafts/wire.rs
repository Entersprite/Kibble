use super::super::{
    labels::Requests,
    proto,
    recovery::build_header,
    rich_message::Utf16Text,
    unsent::{
        identifier, record_id,
        wire::{Collection, Page, composed, timestamp_value, update_mask, write},
    },
};
use crate::{channel_http::CookieStore, pblite::Fields, service_wire::OperationFailure};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{string::String, vec::Vec};

pub(in crate::service_wire::host::provider::google) struct DraftPage {
    pub drafts: Vec<Value>,
    pub cursor: Option<String>,
}

impl DraftPage {
    pub fn decode(page: Page) -> Result<Self, OperationFailure> {
        let drafts = page
            .records
            .into_iter()
            .map(|record| {
                let value = proto::fields(record.wire).map_err(|_| decoding())?;
                decode_record(&Fields::new(&value)).ok_or_else(decoding)
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            drafts,
            cursor: page.cursor,
        })
    }

    pub fn value(self) -> Value {
        let mut page = json!({"drafts":self.drafts});
        if let Some(cursor) = self.cursor {
            page["nextCursor"] = json!(cursor);
        }
        page
    }

    pub fn single(mut self) -> Result<Option<Value>, OperationFailure> {
        if self.drafts.len() > 1 || self.cursor.is_some() {
            return Err(decoding());
        }
        Ok(self.drafts.pop())
    }
}

pub(super) async fn save<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    creating: bool,
    id: &DynamicMessage,
    text: &str,
    annotations: Vec<Wire>,
    reference: Option<DynamicMessage>,
    token: &str,
) -> Result<Option<Value>, OperationFailure> {
    let record = proto::build(
        "UnsentMessage",
        [
            (1, Wire::Message(id.clone())),
            (4, Wire::String(text.into())),
            (5, Wire::List(annotations)),
            (9, Wire::String(token.into())),
        ]
        .into_iter()
        .chain(reference.map(|value| (6, Wire::Message(value))))
        .chain(creating.then_some((7, Wire::I32(2)))),
    );
    let mask = (!creating).then(|| update_mask(&[4, 5, 6, 9], None));
    write(
        session,
        build_header(),
        record,
        mask,
        Collection::Drafts(None),
    )
    .await?
    .map(|row| {
        let row = proto::fields(row.wire).map_err(|_| decoding())?;
        Ok(decode_record(&Fields::new(&row)))
    })
    .transpose()
    .map(Option::flatten)
}

fn decode_record(row: &Fields<'_, '_>) -> Option<Value> {
    if row.integer(7) != Some(2) || row.nested(8).is_some() {
        return None;
    }
    let (record, address) = record_id(&row.nested(1)?)?;
    let changed = row.text(9).filter(|value| !value.is_empty());
    if changed.is_some_and(|value| !identifier(value)) {
        return None;
    }
    let modified = match row.nested(3) {
        Some(date) => Some(timestamp_value(&date, false)?),
        None => None,
    };
    let composed = composed(row, &address)?;
    let text = composed.body["text"].as_str()?;
    let text_index = Utf16Text::new(text);
    let restorable = composed.known_annotations == row.repeated(5).len()
        && (row.nested(6).is_none() || composed.has_quote)
        && composed.known_formats
        && composed.body["mentions"].as_array().is_none_or(|mentions| {
            mentions.iter().all(|value| {
                text_index
                    .slice(
                        value["start"].as_i64().unwrap_or_default(),
                        value["length"].as_i64().unwrap_or_default(),
                    )
                    .is_some()
            })
        });
    let body = composed.body;
    let mut draft = json!({
        "id":{"address":address.value(),"record":record},"body":body,
        "canRestore":restorable
    });
    if let Some(modified) = modified {
        draft["modifiedAt"] = json!(modified);
    }
    if let Some(changed) = changed {
        draft["changeToken"] = json!(changed);
    }
    Some(draft)
}

pub(super) fn decoding() -> OperationFailure {
    Collection::Drafts(None).decoding()
}
