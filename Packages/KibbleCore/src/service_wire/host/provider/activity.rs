use super::fields::Fields;
use crate::{
    service_wire::parse_deadline,
    storage::{Error, ReceiptPosition, ScopedTyping, Storage, ThreadChange},
};
use std::vec::Vec;

pub(super) fn set_typing(storage: &mut Storage<'_>, activity: Fields<'_>) -> Result<(), Error> {
    storage.set_scoped_typing(&ScopedTyping {
        conversation: activity.text("conversationID")?.as_bytes(),
        thread: activity
            .optional_text("threadID")?
            .unwrap_or_default()
            .as_bytes(),
        member: activity.text("member")?.as_bytes(),
        version: activity.integer("version")?,
        typing: activity.boolean("isTyping")?.ok_or(Error::Codec)?,
    })
}

pub(super) fn set_receipts(storage: &mut Storage<'_>, activity: Fields<'_>) -> Result<(), Error> {
    let positions = activity
        .array("positions")?
        .iter()
        .map(|position| {
            let position = Fields::new(position)?;
            let value = position.text("readThrough")?;
            if let Some((_, fraction)) = value.split_once('.') {
                let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
                if !(1..=6).contains(&digits) {
                    return Err(Error::Codec);
                }
            }
            Ok(ReceiptPosition {
                member: position.text("member")?.as_bytes(),
                micros: parse_deadline(value)
                    .map_err(|_| Error::Codec)?
                    .timestamp_micros(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    storage.set_read_receipts(
        activity.text("conversationID")?.as_bytes(),
        activity.boolean("enabled")?,
        positions.into_iter().map(Ok),
    )
}

pub(super) fn apply_thread_change(
    storage: &mut Storage<'_>,
    event: Fields<'_>,
) -> Result<(), Error> {
    let change = event.object("change")?;
    let change = match change.text("type")? {
        "counted" => ThreadChange::Counted {
            messages: change.integer("messages")?.ok_or(Error::Codec)?,
            unread: change.integer("unread")?,
        },
        "read" => ThreadChange::Read(change.time("upTo")?.ok_or(Error::Codec)?),
        "markedUnread" => ThreadChange::MarkedUnread(change.time("at")?),
        "followed" => ThreadChange::Followed(change.boolean("followed")?.ok_or(Error::Codec)?),
        _ => return Err(Error::Codec),
    };
    storage.apply_thread_change(
        event.text("conversationID")?.as_bytes(),
        event.text("threadID")?.as_bytes(),
        change,
    )
}
