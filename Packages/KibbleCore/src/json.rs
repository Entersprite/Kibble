//! Allocation-free JSON scanning with byte ranges for host value codecs.

use crate::utf8::utf8_scalar_width;
use core::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ScanError;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Number {
    Integer(i64),
    Unsigned(u64),
    RequiresCodec,
}

pub(super) enum Kind {
    String { escaped: bool },
    Number(Number),
    Null,
    Other,
}

pub(super) struct Token {
    pub(super) kind: Kind,
    pub(super) range: Range<usize>,
    pub(super) needs_codec: bool,
}

pub(super) struct Cursor<'a> {
    input: &'a [u8],
    offset: usize,
    #[cfg(feature = "provider-host")]
    channel_numbers: bool,
}

impl<'a> Cursor<'a> {
    pub(super) fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            offset: 0,
            #[cfg(feature = "provider-host")]
            channel_numbers: false,
        }
    }

    #[cfg(feature = "provider-host")]
    pub(super) fn for_channel_host(input: &'a [u8]) -> Self {
        Self {
            channel_numbers: true,
            ..Self::new(input)
        }
    }

    pub(super) fn finish(&mut self) -> Result<(), ScanError> {
        if self.peek().is_some() {
            Err(ScanError)
        } else {
            Ok(())
        }
    }

    fn peek(&mut self) -> Option<u8> {
        while matches!(
            self.input.get(self.offset),
            Some(b' ' | b'\n' | b'\r' | b'\t')
        ) {
            self.offset += 1;
        }
        self.input.get(self.offset).copied()
    }

    pub(super) fn take(&mut self, byte: u8) -> bool {
        if self.peek() != Some(byte) {
            return false;
        }
        self.offset += 1;
        true
    }

    pub(super) fn require(&mut self, byte: u8) -> Result<(), ScanError> {
        self.take(byte).then_some(()).ok_or(ScanError)
    }

    fn next_byte(&mut self) -> Result<u8, ScanError> {
        let value = *self.input.get(self.offset).ok_or(ScanError)?;
        self.offset += 1;
        Ok(value)
    }

    /// Iterates a container after its opening delimiter. Preserve the
    /// trailing-comma form used by the existing Foundation decoder.
    pub(super) fn items(
        &mut self,
        close: u8,
        mut item: impl FnMut(&mut Self, usize) -> Result<(), ScanError>,
    ) -> Result<(), ScanError> {
        let mut index = 0;
        while !self.take(close) {
            item(self, index)?;
            if self.take(close) {
                return Ok(());
            }
            self.require(b',')?;
            index += 1;
        }
        Ok(())
    }

    pub(super) fn value(&mut self, depth: usize) -> Result<Token, ScanError> {
        let byte = self.peek().ok_or(ScanError)?;
        if self.depth_exceeded(depth, byte) {
            return Err(ScanError);
        }
        let start = self.offset;
        let mut needs_codec = false;
        let kind = match byte {
            b'[' => {
                self.offset += 1;
                self.items(b']', |json, _| {
                    needs_codec |= json.value(depth + 1)?.needs_codec;
                    Ok(())
                })?;
                Kind::Other
            }
            b'{' => {
                self.offset += 1;
                self.items(b'}', |json, _| {
                    json.require(b'"')?;
                    json.string_contents()?;
                    json.require(b':')?;
                    needs_codec |= json.value(depth + 1)?.needs_codec;
                    Ok(())
                })?;
                Kind::Other
            }
            b'"' => {
                self.offset += 1;
                Kind::String {
                    escaped: self.string_contents()?,
                }
            }
            b't' | b'f' | b'n' => {
                let literal: &[u8] = match byte {
                    b't' => b"true",
                    b'f' => b"false",
                    _ => b"null",
                };
                for &expected in literal {
                    if self.next_byte()? != expected {
                        return Err(ScanError);
                    }
                }
                if byte == b'n' {
                    Kind::Null
                } else {
                    Kind::Other
                }
            }
            b'-' | b'0'..=b'9' => {
                let number = self.number()?;
                needs_codec = number == Number::RequiresCodec;
                #[cfg(feature = "provider-host")]
                if self.channel_numbers && needs_codec {
                    let literal = self.input.get(start..self.offset).ok_or(ScanError)?;
                    serde_json::from_slice::<serde_json::Number>(literal).map_err(|_| ScanError)?;
                }
                Kind::Number(number)
            }
            _ => return Err(ScanError),
        };
        Ok(Token {
            kind,
            range: start..self.offset,
            needs_codec,
        })
    }

    fn depth_exceeded(&self, depth: usize, _byte: u8) -> bool {
        #[cfg(feature = "provider-host")]
        if self.channel_numbers {
            return depth > 512 || (depth == 512 && matches!(_byte, b'[' | b'{'));
        }
        depth >= 128
    }

    /// Reads an unescaped key. Callers using literal field names can hand
    /// escaped keys to their compatibility codec.
    #[cfg(feature = "service")]
    pub(super) fn key(&mut self) -> Result<&'a [u8], ScanError> {
        self.require(b'"')?;
        let start = self.offset;
        if self.string_contents()? {
            return Err(ScanError);
        }
        self.input.get(start..self.offset - 1).ok_or(ScanError)
    }

    fn string_contents(&mut self) -> Result<bool, ScanError> {
        let mut escaped = false;
        loop {
            match self.next_byte()? {
                b'"' => return Ok(escaped),
                0..=31 => return Err(ScanError),
                b'\\' => {
                    escaped = true;
                    match self.next_byte()? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => self.unicode_escape()?,
                        _ => return Err(ScanError),
                    }
                }
                0x80..=0xff => {
                    let tail = self.input.get(self.offset - 1..).ok_or(ScanError)?;
                    let width = utf8_scalar_width(tail)
                        .map_err(|_| ScanError)?
                        .ok_or(ScanError)?;
                    self.offset += width - 1;
                }
                _ => {}
            }
        }
    }

    fn unicode_escape(&mut self) -> Result<(), ScanError> {
        match self.hex_quad()? {
            0xd800..=0xdbff => {
                if self.next_byte()? != b'\\'
                    || self.next_byte()? != b'u'
                    || !(0xdc00..=0xdfff).contains(&self.hex_quad()?)
                {
                    return Err(ScanError);
                }
            }
            0xdc00..=0xdfff => return Err(ScanError),
            _ => {}
        }
        Ok(())
    }

    fn hex_quad(&mut self) -> Result<u16, ScanError> {
        let mut code = 0;
        for _ in 0..4 {
            code = (code << 4) | (self.next_byte()? as char).to_digit(16).ok_or(ScanError)? as u16;
        }
        Ok(code)
    }

    fn number(&mut self) -> Result<Number, ScanError> {
        let negative = self.input.get(self.offset) == Some(&b'-');
        self.offset += usize::from(negative);
        let start = self.offset;
        match self.next_byte()? {
            b'0' => {}
            b'1'..=b'9' => {
                self.digits();
            }
            _ => return Err(ScanError),
        }
        let end = self.offset;
        if self.skip_raw(b'.') {
            self.require_digits()?;
        }
        if self.skip_raw(b'e') || self.skip_raw(b'E') {
            let _ = self.skip_raw(b'+') || self.skip_raw(b'-');
            self.require_digits()?;
        }
        if self.offset != end {
            return Ok(Number::RequiresCodec);
        }

        let digits = self.input.get(start..end).ok_or(ScanError)?;
        let magnitude = digits.iter().try_fold(0u64, |n, &digit| {
            n.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
        });
        Ok(match magnitude {
            Some(magnitude) if negative && magnitude <= 1 << 63 => {
                Number::Integer(0u64.wrapping_sub(magnitude) as i64)
            }
            Some(magnitude) if !negative && magnitude <= i64::MAX as u64 => {
                Number::Integer(magnitude as i64)
            }
            Some(magnitude) if !negative => Number::Unsigned(magnitude),
            _ => Number::RequiresCodec,
        })
    }

    fn skip_raw(&mut self, byte: u8) -> bool {
        if self.input.get(self.offset) != Some(&byte) {
            return false;
        }
        self.offset += 1;
        true
    }

    fn digits(&mut self) {
        while self.input.get(self.offset).is_some_and(u8::is_ascii_digit) {
            self.offset += 1;
        }
    }

    fn require_digits(&mut self) -> Result<(), ScanError> {
        let before = self.offset;
        self.digits();
        if self.offset == before {
            Err(ScanError)
        } else {
            Ok(())
        }
    }
}
