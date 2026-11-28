use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use serde_json::Value;
use std::{fmt::Write, format, string::String};

pub(super) fn cookie_value<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    header
        .split(';')
        .filter_map(|cookie| cookie.trim().split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
}

pub(super) fn append_proof(
    output: &mut String,
    label: &str,
    cookie: &str,
    origin: &str,
    timestamp: i64,
) {
    let input = format!("{timestamp} {cookie} {origin}");
    let proof = digest(&SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes());
    if !output.is_empty() {
        output.push(' ');
    }
    write!(output, "{label} {timestamp}_").expect("writing to String is infallible");
    for byte in proof.as_ref() {
        write!(output, "{byte:02x}").expect("writing to String is infallible");
    }
}

pub(super) fn wiz_fields(body: &[u8]) -> Option<Value> {
    const MARKER: &[u8] = b"WIZ_global_data";
    let offset = body
        .windows(MARKER.len())
        .position(|window| window == MARKER)?
        + MARKER.len();
    let rest = body[offset..]
        .trim_ascii_start()
        .strip_prefix(b"=")?
        .trim_ascii_start();
    let object = rest.strip_prefix(b"(").unwrap_or(rest).trim_ascii_start();
    serde_json::Deserializer::from_slice(object)
        .into_iter::<Value>()
        .next()?
        .ok()
}
