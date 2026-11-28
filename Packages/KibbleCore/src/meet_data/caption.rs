use super::{
    Error,
    Value::{Bytes, Message, Number},
    emit, identifier, number, numeric, payload, present, repeated, required, text, valid,
};

const FRAME_LIMIT: usize = 256_000;
const UPDATE_LIMIT: usize = 128;
const ROW_LIMIT: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Configure,
    Subscribe,
}

impl Command {
    fn field(self) -> u64 {
        match self {
            Self::Configure => 2,
            Self::Subscribe => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Resource {
    pub id: u64,
    pub version: u64,
}

pub struct Caption<'a> {
    pub resource: Resource,
    pub text: &'a str,
    pub speaker: Option<&'a str>,
    pub speaker_number: i32,
    pub display_language: Option<&'a str>,
    pub spoken_language: Option<&'a str>,
    pub is_final: bool,
}

pub enum Update<'a> {
    Caption(Caption<'a>),
    Deletion(Resource),
    Settings { version: u64, value: &'a [u8] },
}

pub fn subscribe(sequence: u64, write: impl FnMut(&[u8])) -> Result<(), Error> {
    request(
        Command::Subscribe,
        sequence,
        &[Number(1, 1), Number(2, 1)],
        write,
    )
}

pub fn configure(
    spoken: &str,
    display: &str,
    automatic: bool,
    sequence: u64,
    write: impl FnMut(&[u8]),
) -> Result<(), Error> {
    if !language(spoken) || !language(display) {
        return Err(Error::InvalidIdentifier);
    }
    let config = [
        Bytes(2, display.as_bytes()),
        Bytes(3, spoken.as_bytes()),
        Number(8, 1),
    ];
    let fields = if automatic { &config[..] } else { &config[..2] };
    request(Command::Configure, sequence, &[Message(1, fields)], write)
}

pub fn disable(sequence: u64, write: impl FnMut(&[u8])) -> Result<(), Error> {
    request(Command::Configure, sequence, &[Bytes(1, &[])], write)
}

fn request(
    command: Command,
    sequence: u64,
    payload: &[super::Value<'_>],
    mut write: impl FnMut(&[u8]),
) -> Result<(), Error> {
    if sequence == 0 {
        return Err(Error::InvalidIdentifier);
    }
    emit(
        &[Message(
            2,
            &[Number(1, sequence), Message(command.field(), payload)],
        )],
        &mut write,
    );
    Ok(())
}

pub fn status(data: &[u8], command: Command, sequence: u64) -> Result<u64, Error> {
    validate_frame(data)?;
    let reply = required(data, 2)?;
    if numeric(reply, 1)? != Some(sequence) || number(reply, 10001)? != 0 {
        return Err(Error::Malformed);
    }
    let result = command.field() + 1;
    let code = match payload(reply, 2)? {
        Some(status) => number(status, 1)?,
        None if present(reply, result) => 0,
        None => return Err(Error::Malformed),
    };
    if code == 0 {
        let opposite = if command == Command::Configure { 4 } else { 3 };
        if present(reply, opposite) {
            return Err(Error::Malformed);
        }
        if let Some(result) = payload(reply, result)? {
            valid(result)?;
        }
    }
    Ok(code)
}

pub fn updates(data: &[u8], mut visit: impl FnMut(Update<'_>)) -> Result<(), Error> {
    validate_frame(data)?;
    if repeated(data, 1)
        .chain(repeated(data, 4))
        .take(UPDATE_LIMIT + 1)
        .count()
        > UPDATE_LIMIT
    {
        return Err(Error::Malformed);
    }
    for row in repeated(data, 1) {
        if let Ok(caption) = caption(row) {
            visit(Update::Caption(caption));
        } else if let Ok((version, value)) = settings(row) {
            visit(Update::Settings { version, value });
        }
    }
    for row in repeated(data, 4) {
        if numeric(row, 3) == Ok(Some(1)) {
            if let Ok(value) = resource(row) {
                visit(Update::Deletion(value));
            }
        }
    }
    Ok(())
}

fn settings(data: &[u8]) -> Result<(u64, &[u8]), Error> {
    let value = required(data, 4)?;
    if present(data, 3) || present(data, 6) {
        return Err(Error::Malformed);
    }
    Ok((number(data, 2)?, value))
}

fn caption(data: &[u8]) -> Result<Caption<'_>, Error> {
    let value = required(data, 3)?;
    valid(value)?;
    if present(data, 4) || present(data, 6) {
        return Err(Error::Malformed);
    }
    let is_final = number(data, 10000)?;
    if is_final > 1 {
        return Err(Error::Malformed);
    }
    Ok(Caption {
        resource: resource(data)?,
        text: caption_text(value, 3, 16000)?.unwrap_or(""),
        speaker: caption_text(value, 6, 512)?,
        speaker_number: number(value, 1)? as i32,
        display_language: caption_text(value, 4, 64)?,
        spoken_language: caption_text(value, 5, 64)?,
        is_final: is_final == 1,
    })
}

fn caption_text(data: &[u8], field: u64, limit: usize) -> Result<Option<&str>, Error> {
    Ok(text(data, field, limit)?.filter(|value| !value.is_empty()))
}

fn resource(data: &[u8]) -> Result<Resource, Error> {
    Ok(Resource {
        id: number(data, 1)?,
        version: number(data, 2)?,
    })
}

pub fn acknowledge(resources: &[Resource], mut write: impl FnMut(&[u8])) {
    for resource in resources.iter().take(UPDATE_LIMIT) {
        let mut fields = [Number(3, 1); 3];
        let mut count = 0;
        for (tag, value) in [(1, resource.id), (2, resource.version)] {
            if value != 0 {
                fields[count] = Number(tag, value);
                count += 1;
            }
        }
        emit(
            &[Message(1, fields.get(..=count).unwrap_or_default())],
            &mut write,
        );
    }
}

pub fn acknowledge_settings(versions: &[u64], mut write: impl FnMut(&[u8])) {
    for &version in versions.iter().take(UPDATE_LIMIT) {
        let fields = [Number(2, version), Number(4, 1)];
        let start = usize::from(version == 0);
        emit(
            &[Message(1, fields.get(start..).unwrap_or_default())],
            &mut write,
        );
    }
}

pub enum Language<'a> {
    Live(&'a str),
    Translation { spoken: &'a str, display: &'a str },
}

/// Returns whether the frame supplied translation rows, even if none yielded a pair.
pub fn languages(
    data: &[u8],
    live: u64,
    alternate: u64,
    pairs: u64,
    mut visit: impl FnMut(Language<'_>),
) -> Result<bool, Error> {
    validate_frame(data)?;
    visit_tags(data, live, alternate, |tag| {
        visit(Language::Live(tag));
        Ok(())
    })?;
    let pair_count = repeated(data, pairs).take(ROW_LIMIT + 1).count();
    if pair_count > ROW_LIMIT {
        return Err(Error::Malformed);
    }
    // Only the active language's deduplication table is needed. Keep the
    // dictionary out of the parser and place a fixed bound on each work loop.
    let mut sources = Tags::new();
    for row in repeated(data, pairs) {
        let spoken = identifier(row, 1, 63)?;
        if !language(spoken) {
            return Err(Error::Malformed);
        }
        sources.insert(spoken)?;
    }
    for &spoken in sources.values() {
        let mut targets = Tags::new();
        for row in repeated(data, pairs).filter(|row| identifier(row, 1, 63) == Ok(spoken)) {
            visit_tags(row, 2, 3, |tag| {
                if tag != spoken {
                    targets.insert(tag)?;
                }
                Ok(())
            })?;
        }
        for &display in targets.values() {
            visit(Language::Translation { spoken, display });
        }
    }
    Ok(pair_count != 0)
}

fn visit_tags<'a>(
    data: &'a [u8],
    first: u64,
    second: u64,
    mut visit: impl FnMut(&'a str) -> Result<(), Error>,
) -> Result<(), Error> {
    let values = || repeated(data, first).chain(repeated(data, second));
    if values().take(513).count() > 512 {
        return Err(Error::Malformed);
    }
    let mut seen = Tags::new();
    for tag in values().filter_map(super::utf8).filter(|tag| language(tag)) {
        if seen.insert(tag)? {
            visit(tag)?;
        }
    }
    Ok(())
}

struct Tags<'a> {
    values: [&'a str; ROW_LIMIT],
    count: usize,
}

impl<'a> Tags<'a> {
    fn new() -> Self {
        Self {
            values: [""; ROW_LIMIT],
            count: 0,
        }
    }

    fn values(&self) -> &[&'a str] {
        self.values.get(..self.count).unwrap_or_default()
    }

    fn insert(&mut self, value: &'a str) -> Result<bool, Error> {
        if self.values().contains(&value) {
            return Ok(false);
        }
        *self.values.get_mut(self.count).ok_or(Error::Malformed)? = value;
        self.count += 1;
        Ok(true)
    }
}

fn validate_frame(data: &[u8]) -> Result<(), Error> {
    if data.len() > FRAME_LIMIT {
        return Err(Error::Malformed);
    }
    valid(data)
}

pub fn language(tag: &str) -> bool {
    (2..=63).contains(&tag.len())
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}
