use kibble_core::service_wire::{EventPage, Request, Response, Version, WireError};
use std::io::{self, BufRead, Write};

fn main() -> io::Result<()> {
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let (mode, json) = line
            .split_once(' ')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected mode and JSON"))?;
        let bytes = json.as_bytes();
        let encoded = match mode {
            "request" => Request::decode(bytes).and_then(Request::encode),
            "response" => Response::decode(bytes).and_then(Response::encode),
            "event-page" => EventPage::decode(bytes)
                .and_then(|page| page.encode().map_err(|_| WireError::InvalidValue)),
            "version" => Version::decode(bytes).and_then(|peer| {
                let Ok(negotiated) = Version::CURRENT.negotiate(peer) else {
                    return Ok(Vec::new());
                };
                negotiated.encode()
            }),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown mode")),
        };
        match encoded {
            Ok(bytes) if bytes.is_empty() => writeln!(output, "service-error incompatibleVersion")?,
            Ok(bytes) => {
                output.write_all(b"ok ")?;
                output.write_all(&bytes)?;
                output.write_all(b"\n")?;
            }
            Err(error) => {
                let category = match error {
                    WireError::MissingField => "keyNotFound",
                    WireError::NullField => "valueNotFound",
                    WireError::WrongType => "typeMismatch",
                    WireError::InvalidValue => "other",
                };
                writeln!(output, "decode-error {category}")?;
            }
        }
    }
    Ok(())
}
