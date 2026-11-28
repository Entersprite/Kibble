use super::{WireError, object, parse, parse_deadline, string};
use crate::storage::{Error, LegacyLinkCodec, LegacyLinkFields};
use std::string::String;

/// Decodes persisted link records for a native registry host.
#[derive(Default)]
pub struct RegistryLinkHistory {
    phase: String,
}

impl LegacyLinkCodec for RegistryLinkHistory {
    fn inspect(&mut self, record: &[u8]) -> Result<LegacyLinkFields<'_>, Error> {
        let (phase, born_at) = decode_link(record).map_err(|_| Error::Codec)?;
        self.phase = phase;
        Ok(LegacyLinkFields {
            phase: self.phase.as_bytes(),
            born_at,
        })
    }
}

fn decode_link(record: &[u8]) -> Result<(String, Option<f64>), WireError> {
    let mut fields = object(parse(record)?)?;
    for name in [
        "id",
        "principalID",
        "deviceID",
        "accountID",
        "generation",
        "label",
    ] {
        string(fields.required(name)?)?;
    }
    for name in [
        "targetAccountID",
        "previousGeneration",
        "removalRevision",
        "resolvedAccountID",
        "selfID",
    ] {
        fields.optional(name).map(string).transpose()?;
    }
    parse_deadline(&string(fields.required("expiresAt")?)?)?;
    let phase = string(fields.required("phase")?)?;
    let operation_id = string(fields.required("operationID")?)?;
    Ok((phase, client_operation_birth(&operation_id)))
}

pub(super) fn client_operation_birth(id: &str) -> Option<f64> {
    let (milliseconds, uuid) = id.strip_prefix("op1:")?.split_once(':')?;
    if (milliseconds.len() > 1 && milliseconds.starts_with('0'))
        || !milliseconds.bytes().all(|byte| byte.is_ascii_digit())
        || !is_canonical_uuid(uuid)
    {
        return None;
    }
    let milliseconds = milliseconds.parse::<i64>().ok()?;
    // Swift Date stores seconds relative to 2001 and converts back before persisting.
    const REFERENCE_EPOCH: f64 = 978_307_200.0;
    Some((milliseconds as f64 / 1_000.0 - REFERENCE_EPOCH) + REFERENCE_EPOCH)
}

fn is_canonical_uuid(uuid: &str) -> bool {
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'A'..=b'F'),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_history_recovers_the_phase_and_swift_operation_birth_only() {
        let record =
            br#"{"id":"link","principalID":"owner","deviceID":"device","accountID":"account",
            "generation":"candidate","label":"fixture","expiresAt":"2025-01-02T00:00:00.000Z",
            "phase":"future phase","operationID":"op1:1:00112233-4455-6677-8899-AABBCCDDEEFF"}"#;
        let mut codec = RegistryLinkHistory::default();
        let fields = codec.inspect(record).unwrap();
        assert_eq!(fields.phase, b"future phase");
        assert_eq!(fields.born_at, Some(0.001_000_046_730_041_504));
        assert_eq!(
            client_operation_birth("op1:01:00112233-4455-6677-8899-AABBCCDDEEFF"),
            None
        );
        assert_eq!(
            client_operation_birth("op1:1:00112233-4455-6677-8899-aabbccddeeff"),
            None
        );
        assert!(matches!(
            codec.inspect(br#"{"phase":"pending"}"#),
            Err(Error::Codec)
        ));
    }
}
