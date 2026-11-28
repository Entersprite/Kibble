use super::{
    Error,
    Value::{Bytes, Message, Number},
    emit, good_text, identifier, numeric, payload, present, repeated, required, text, valid,
};

pub const EMOJI: [&str; 9] = ["❤️", "👍", "🎉", "👏", "😂", "😮", "😢", "🤔", "👎"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Recipient {
    Everyone,
    WaitingRoom,
}

impl Recipient {
    pub fn value(self) -> u64 {
        match self {
            Self::Everyone => 0,
            Self::WaitingRoom => 2,
        }
    }
}

pub fn react(value: &str, sequence: u64, mut write: impl FnMut(&[u8])) -> Result<(), Error> {
    if sequence == 0 || !EMOJI.contains(&value) {
        return Err(Error::InvalidIdentifier);
    }
    emit(
        &[Message(
            1,
            &[
                Number(1, sequence),
                Message(2, &[Message(1, &[Bytes(1, value.as_bytes())])]),
            ],
        )],
        &mut write,
    );
    Ok(())
}

pub fn send(
    value: &str,
    sequence: u64,
    recipient: Recipient,
    mut write: impl FnMut(&[u8]),
) -> Result<(), Error> {
    if !good_text(value, 4000) {
        return Err(Error::InvalidIdentifier);
    }
    emit(
        &[Message(
            1,
            &[
                Number(1, sequence),
                Message(
                    3,
                    &[Message(
                        1,
                        &[Message(
                            2,
                            &[
                                Number(3, sequence),
                                Message(5, &[Bytes(1, value.as_bytes())]),
                                Number(6, 1),
                                Number(10, recipient.value()),
                            ],
                        )],
                    )],
                ),
            ],
        )],
        &mut write,
    );
    Ok(())
}

pub fn set_pin(
    name: &str,
    pinned: bool,
    sequence: u64,
    mut write: impl FnMut(&[u8]),
) -> Result<(), Error> {
    if !good_text(name, 512) {
        return Err(Error::InvalidIdentifier);
    }
    emit(
        &[Message(
            1,
            &[
                Number(1, sequence),
                Message(
                    4,
                    &[Message(
                        1,
                        &[
                            Message(
                                1,
                                &[Bytes(1, name.as_bytes()), Number(7, u64::from(pinned))],
                            ),
                            Message(2, &[Bytes(1, b"is_pinned")]),
                        ],
                    )],
                ),
            ],
        )],
        &mut write,
    );
    Ok(())
}

pub struct Reaction<'a> {
    pub emoji: &'a str,
    pub device: &'a str,
    pub display_name: &'a str,
}

pub fn reactions(data: &[u8], mut visit: impl FnMut(Reaction<'_>)) -> Result<(), Error> {
    valid(data)?;
    if data.len() > 64000 || !present(data, 1) {
        return Ok(());
    }
    let push = required(data, 1)?;
    for group in repeated(push, 1).take(32) {
        let emoji = identifier(required(group, 1)?, 1, usize::MAX)?;
        if !EMOJI.contains(&emoji) {
            continue;
        }
        for device in repeated(group, 6).take(64) {
            let name = identifier(device, 1, 512)?;
            visit(Reaction {
                emoji,
                device: name,
                display_name: text(device, 2, 16000)
                    .ok()
                    .flatten()
                    .unwrap_or("Participant"),
            });
        }
    }
    Ok(())
}

pub struct Reply<'a> {
    body: &'a [u8],
    pub status: u64,
}

impl<'a> Reply<'a> {
    pub fn read(data: &'a [u8], sequence: u64) -> Result<Self, Error> {
        let body = required(data, 1)?;
        if numeric(body, 1)? != Some(sequence) {
            return Err(Error::Malformed);
        }
        let status = match payload(body, 2)? {
            Some(message) => super::number(message, 1)?,
            None if present(body, 4) || present(body, 5) => 0,
            None => return Err(Error::Malformed),
        };
        Ok(Self { body, status })
    }

    pub fn create_message(&self) -> Result<&'a [u8], Error> {
        required(required(self.body, 4)?, 1)
    }

    pub fn confirmed_create(&self, recipient: Recipient) -> Result<&'a [u8], Error> {
        self.accepted()?;
        let message = self.create_message()?;
        valid(message)?;
        if recipient == Recipient::Everyone {
            public_recipient(message)
                .then_some(message)
                .ok_or(Error::Malformed)
        } else {
            if !waiting_text(message) {
                return Err(Error::Malformed);
            }
            let name = identifier(message, 1, usize::MAX)?;
            let value = text(required(message, 5)?, 1, 16000)?.ok_or(Error::Malformed)?;
            if !good_text(name, 512) || !good_text(value, 4000) {
                return Err(Error::InvalidIdentifier);
            }
            Ok(message)
        }
    }

    pub fn create_revision(&self) -> Option<u64> {
        self.accepted().ok()?;
        revision(required(self.body, 4).ok()?)
    }

    pub fn pin_revision(&self, name: &str, pinned: bool) -> Result<Option<u64>, Error> {
        self.accepted()?;
        let Some(update) = payload(self.body, 5)? else {
            return Ok(None);
        };
        if !present(update, 1) {
            return Ok(None);
        }
        let message = required(update, 1)?;
        if !present(message, 1) {
            return Ok(None);
        }
        if identifier(message, 1, usize::MAX)? != name || !public_recipient(message) {
            return Err(Error::Malformed);
        }
        Ok((pin(message) == Some(pinned))
            .then(|| revision(update))
            .flatten())
    }

    fn accepted(&self) -> Result<(), Error> {
        if self.status == 0 {
            Ok(())
        } else {
            Err(Error::Rejected)
        }
    }
}

pub fn message_type(message: &[u8]) -> Option<u64> {
    numeric(message, 6).ok().flatten()
}

pub fn message_recipient(message: &[u8]) -> Option<u64> {
    numeric(message, 10).ok().flatten()
}

pub fn public_text(message: &[u8]) -> bool {
    message_type(message) == Some(1) && public_recipient(message)
}

pub fn waiting_text(message: &[u8]) -> bool {
    message_type(message) == Some(1) && message_recipient(message) == Some(2)
}

pub fn public_pin(message: &[u8]) -> Option<bool> {
    public_text(message).then(|| pin(message)).flatten()
}

pub fn timestamp(message: &[u8]) -> Option<(u64, u64)> {
    let time = required(message, 4).ok()?;
    let seconds = numeric(time, 1).ok()??;
    let nanos = numeric(time, 2).ok().flatten().unwrap_or_default();
    (seconds <= 253_402_300_799 && nanos < 1_000_000_000).then_some((seconds, nanos))
}

fn revision(update: &[u8]) -> Option<u64> {
    let value = text(update, 5, 16000).ok()??;
    // Swift Split omits empty segments by default.
    let start = value.bytes().position(|byte| byte != b'-')?;
    let suffix = value.get(start..)?;
    let end = suffix
        .bytes()
        .position(|byte| byte == b'-')
        .unwrap_or(suffix.len());
    suffix
        .get(..end)?
        .parse()
        .ok()
        .filter(|revision| *revision > 0)
}

fn public_recipient(message: &[u8]) -> bool {
    matches!(numeric(message, 10), Ok(None | Some(0 | 1 | 4)))
}

fn pin(message: &[u8]) -> Option<bool> {
    match numeric(message, 7).ok()? {
        None | Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    }
}
