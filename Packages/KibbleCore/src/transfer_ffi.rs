use crate::transfer::{ChunkBounds, ChunkError, ChunkKind, ChunkSpan};

#[unsafe(no_mangle)]
pub extern "C" fn kibble_transfer_validate_chunk(
    writing: bool,
    offset: i64,
    count: i64,
    body_bytes: usize,
) -> u32 {
    let kind = if writing {
        ChunkKind::Write
    } else {
        ChunkKind::Read
    };
    ChunkBounds::validate(kind, offset, count, body_bytes)
        .err()
        .map_or(0, |error| error as u32)
}

#[repr(C)]
#[derive(Default)]
pub struct TransferSpan {
    next_offset: u64,
    count: usize,
    status: u32,
    is_complete: bool,
    identical_retry_required: bool,
}

impl TransferSpan {
    fn from_result(result: Result<(ChunkSpan, bool), ChunkError>) -> Self {
        match result {
            Ok((span, retry)) => Self {
                next_offset: span.next_offset,
                count: span.count,
                status: 0,
                is_complete: span.is_complete,
                identical_retry_required: retry,
            },
            Err(error) => Self {
                status: error as u32,
                ..Self::default()
            },
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_transfer_read_span(offset: i64, count: i64, length: u64) -> TransferSpan {
    TransferSpan::from_result(
        ChunkBounds::new(offset, count)
            .and_then(|bounds| bounds.read_span(length))
            .map(|span| (span, false)),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_transfer_write_span(
    offset: i64,
    count: i64,
    staged: u64,
    length: u64,
) -> TransferSpan {
    TransferSpan::from_result(
        ChunkBounds::new(offset, count)
            .and_then(|bounds| bounds.write_span(staged, length))
            .map(|span| (span.chunk, span.identical_retry_required)),
    )
}
