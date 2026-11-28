//! Bounded, meeting-scoped collections and observations.

#[path = "activities_confirmation.rs"]
mod confirmation;
#[path = "activities_projection.rs"]
mod projection;
pub use confirmation::{Rule, confirms};
pub use projection::*;

use super::{
    Error, Value::Bytes, dcrpc, emit, fields, numeric, payload, present, repeated, required, valid,
};

const MALFORMED: Error = Error::Malformed;
const COLLECTIONS: [u64; 8] = [1, 3, 4, 5, 6, 7, 8, 9];

pub fn sync(space: &str, mut write: impl FnMut(&[u8])) {
    emit(&[Bytes(1, space.as_bytes())], &mut write);
    for tag in [2, 4, 5, 6, 7, 8, 9, 10] {
        emit(&[Bytes(tag, b"")], &mut write);
    }
}

#[derive(Clone, Copy)]
pub enum Observation<'a> {
    Full {
        field: u64,
        version: u64,
    },
    Row {
        field: u64,
        value: &'a [u8],
        global_name: Option<&'a str>,
    },
    Unavailable {
        field: u64,
    },
}

pub fn snapshot<'a>(
    data: &'a [u8],
    space: &str,
    isolate: bool,
    mut visit: impl FnMut(Observation<'a>),
) -> Result<(), Error> {
    valid(data)?;
    for field in COLLECTIONS {
        if let Err(error) = inspect(data, space, field, &mut visit) {
            if !isolate {
                return Err(error);
            }
            visit(Observation::Unavailable { field });
        }
    }
    Ok(())
}

pub(crate) fn full(data: &[u8], tag: u64, strict_delta: bool) -> Result<Option<&[u8]>, Error> {
    let Some(wrapper) = payload(data, tag)? else {
        return Ok(None);
    };
    if strict_delta {
        valid(wrapper)?;
    }
    let mut variants = fields(wrapper).filter(|(field, _)| matches!(field.number, 1 | 2));
    let Some((variant, _)) = variants.next() else {
        return Ok(None);
    };
    if variants.next().is_some() {
        return Err(MALFORMED);
    }
    match variant.number {
        2 => required(wrapper, 2).map(Some),
        1 if !strict_delta || variant.wire_type == 2 => Ok(None),
        _ => Err(MALFORMED),
    }
}

pub(crate) fn version(full: &[u8], strict_metadata: bool) -> Result<u64, Error> {
    let metadata = required(full, 1)?;
    // The Swift observer treated a response without a readable version tag as
    // an omitted version. Hosted writes still require valid metadata bytes.
    let version = if strict_metadata || present(metadata, 1) {
        numeric(metadata, 1)?.unwrap_or_default()
    } else {
        0
    };
    (version <= i64::MAX as u64)
        .then_some(version)
        .ok_or(MALFORMED)
}

fn inspect<'a>(
    data: &'a [u8],
    space: &str,
    field: u64,
    visit: &mut impl FnMut(Observation<'a>),
) -> Result<(), Error> {
    let Some(full) = full(data, field, false)? else {
        return Ok(());
    };
    let version = version(full, false)?;
    let single = match field {
        1 => {
            let value = required(full, 2)?;
            if dcrpc::text(value, 1)? != space {
                return Err(MALFORMED);
            }
            Some(value)
        }
        8 => {
            // A metadata-only breakout snapshot proves an empty collection.
            let value = payload(full, 2)?.unwrap_or(b"");
            validate_rows(repeated(value, 4), field, space, 100)?;
            Some(value)
        }
        _ => {
            validate_rows(repeated(full, 2), field, space, 256)?;
            None
        }
    };
    visit(Observation::Full { field, version });
    for value in single
        .into_iter()
        .chain(repeated(full, 2).filter(|_| single.is_none()))
    {
        let global_name = if (4..=7).contains(&field) {
            dcrpc::text(value, 1)
                .ok()
                .filter(|name| global_resource(name, field))
        } else {
            None
        };
        visit(Observation::Row {
            field,
            value,
            global_name,
        });
    }
    Ok(())
}

fn validate_rows<'a>(
    rows: impl Iterator<Item = &'a [u8]>,
    field: u64,
    space: &str,
    limit: usize,
) -> Result<(), Error> {
    let mut seen: [Option<&str>; 256] = [None; 256];
    for (index, row) in rows.enumerate() {
        let name = dcrpc::text(row, 1)?;
        let scoped = match field {
            3 => true,
            8 => breakout_resource(name, space),
            _ => in_space(name, space) || global_resource(name, field),
        };
        if index >= limit
            || name.len() > 512
            || !scoped
            || (field != 3 && name.as_bytes().windows(2).any(|bytes| bytes == b".."))
            || seen.iter().flatten().any(|&existing| existing == name)
        {
            return Err(MALFORMED);
        }
        *seen.get_mut(index).ok_or(MALFORMED)? = Some(name);
    }
    Ok(())
}

fn in_space(name: &str, space: &str) -> bool {
    name.as_bytes()
        .strip_prefix(space.as_bytes())
        .is_some_and(|suffix| suffix.starts_with(b"/"))
}

pub fn breakout_resource(name: &str, space: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return true;
    }
    in_space(name, space)
        && bytes.starts_with(b"spaces/")
        && bytes.len() <= 512
        && !bytes.windows(2).any(|bytes| bytes == b"..")
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'?' | b'#'))
}

pub fn global_resource(name: &str, field: u64) -> bool {
    if name.len() > 512 {
        return false;
    }
    let (root, child) = match field {
        4 => (b"pollSeries".as_slice(), Some(b"polls".as_slice())),
        5 => (b"pollSeries".as_slice(), None),
        6 => (b"questionSeries".as_slice(), Some(b"questions".as_slice())),
        7 => (b"questionSeries".as_slice(), None),
        _ => return false,
    };
    let mut parts = name.as_bytes().split(|&byte| byte == b'/');
    let root_matches = parts.next() == Some(root);
    let parent = parts.next().is_some_and(resource_id);
    if let Some(child) = child {
        root_matches
            && parent
            && parts.next() == Some(child)
            && parts.next().is_some_and(resource_id)
            && parts.next().is_none()
    } else {
        root_matches && parent && parts.next().is_none()
    }
}

fn resource_id(value: &[u8]) -> bool {
    !value.is_empty()
        && value
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub const fn accepts_version(current: Option<u64>, observed: u64) -> bool {
    match current {
        Some(current) => observed >= current,
        None => true,
    }
}

fn display_text(data: &[u8], field: u64) -> Option<&str> {
    let value = required(data, field).ok()?;
    if value.len() > 16_000 || value.iter().any(|&byte| byte == 0) {
        return None;
    }
    dcrpc::wire_text(value)
}

fn number(data: &[u8], field: u64) -> Option<u64> {
    numeric(data, field).ok().flatten()
}

fn message(data: &[u8], field: u64) -> Option<&[u8]> {
    payload(data, field).ok().flatten()
}
