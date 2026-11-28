//! Byte-transfer rules shared by the embedded and native service hosts.

pub const MAXIMUM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChunkKind {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum ChunkError {
    InvalidRequest = 1,
    FrameTooLarge = 2,
    OperationConflict = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChunkBounds {
    offset: u64,
    count: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChunkSpan {
    pub count: usize,
    pub next_offset: u64,
    pub is_complete: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UploadSpan {
    pub chunk: ChunkSpan,
    pub identical_retry_required: bool,
}

impl ChunkBounds {
    pub fn validate(
        kind: ChunkKind,
        offset: i64,
        count: i64,
        body_bytes: usize,
    ) -> Result<Self, ChunkError> {
        if body_bytes > MAXIMUM_CHUNK_BYTES {
            return Err(ChunkError::FrameTooLarge);
        }
        let bounds = Self::new(offset, count)?;
        let expected = match kind {
            ChunkKind::Read => 0,
            ChunkKind::Write => bounds.count,
        };
        (body_bytes == expected)
            .then_some(bounds)
            .ok_or(ChunkError::InvalidRequest)
    }

    pub(crate) fn new(offset: i64, count: i64) -> Result<Self, ChunkError> {
        if offset < 0
            || !(1..=MAXIMUM_CHUNK_BYTES as i64).contains(&count)
            || offset.checked_add(count).is_none()
        {
            return Err(ChunkError::InvalidRequest);
        }
        Ok(Self {
            offset: offset as u64,
            count: count as usize,
        })
    }

    pub fn offset(self) -> u64 {
        self.offset
    }

    pub fn read_span(self, length: u64) -> Result<ChunkSpan, ChunkError> {
        let remaining = length
            .checked_sub(self.offset)
            .ok_or(ChunkError::InvalidRequest)?;
        let count = (self.count as u64).min(remaining);
        Ok(ChunkSpan {
            count: count as usize,
            next_offset: self.offset + count,
            is_complete: count == remaining,
        })
    }

    pub fn write_span(self, staged: u64, length: u64) -> Result<UploadSpan, ChunkError> {
        let next_offset = self.offset + self.count as u64;
        if self.offset > staged || next_offset > length {
            return Err(ChunkError::InvalidRequest);
        }
        let retry = self.offset < staged;
        if retry && next_offset > staged {
            return Err(ChunkError::OperationConflict);
        }
        Ok(UploadSpan {
            chunk: ChunkSpan {
                count: self.count,
                next_offset,
                is_complete: next_offset == length,
            },
            identical_retry_required: retry,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_offsets_and_bodies_with_the_existing_size_precedence() {
        use ChunkError::{FrameTooLarge, InvalidRequest};
        use ChunkKind::{Read, Write};
        assert_eq!(
            ChunkBounds::validate(Read, -1, 0, MAXIMUM_CHUNK_BYTES + 1),
            Err(FrameTooLarge)
        );
        for (kind, offset, count, body) in [
            (Read, -1, 10, 0),
            (Read, 0, 0, 0),
            (Read, 0, MAXIMUM_CHUNK_BYTES as i64 + 1, 0),
            (Read, i64::MAX, 1, 0),
            (Read, 0, 1, 1),
            (Write, 0, 2, 1),
        ] {
            assert_eq!(
                ChunkBounds::validate(kind, offset, count, body),
                Err(InvalidRequest)
            );
        }
        assert!(ChunkBounds::validate(Write, i64::MAX - 1, 1, 1).is_ok());
    }

    #[test]
    fn clips_reads_and_only_allows_whole_retries_or_an_append() {
        let chunk = ChunkBounds::new(3, 3).unwrap();
        assert_eq!(
            chunk.read_span(5).unwrap(),
            ChunkSpan {
                count: 2,
                next_offset: 5,
                is_complete: true
            }
        );
        assert_eq!(
            chunk.read_span(3).unwrap(),
            ChunkSpan {
                count: 0,
                next_offset: 3,
                is_complete: true
            }
        );
        assert_eq!(chunk.read_span(2), Err(ChunkError::InvalidRequest));
        assert_eq!(chunk.write_span(2, 6), Err(ChunkError::InvalidRequest));
        assert_eq!(chunk.write_span(3, 5), Err(ChunkError::InvalidRequest));
        assert_eq!(chunk.write_span(4, 6), Err(ChunkError::OperationConflict));
        assert!(!chunk.write_span(3, 7).unwrap().identical_retry_required);
        let retry = chunk.write_span(6, 6).unwrap();
        assert!(retry.identical_retry_required);
        assert_eq!(
            retry.chunk,
            ChunkSpan {
                count: 3,
                next_offset: 6,
                is_complete: true
            }
        );
    }
}
