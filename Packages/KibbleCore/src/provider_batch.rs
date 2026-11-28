const MAX_PROVIDER_EVENTS: usize = 256;
const MAX_DIRECTORY_ROWS: usize = 4096;
const MAX_CHECKPOINT_BYTES: usize = 512 * 1024;
const MAX_ID_BYTES: usize = 128;
const MAX_PROJECTION_BYTES: usize = 2 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Checkpoints {
    pub previous_bytes: usize,
    pub next_bytes: usize,
}

impl Checkpoints {
    fn fits(self) -> bool {
        self.previous_bytes <= MAX_CHECKPOINT_BYTES && self.next_bytes <= MAX_CHECKPOINT_BYTES
    }
}

/// Bounds checked before reading the directory baseline or decoding work.
pub fn accepts_ingress(
    events: usize,
    conversations: usize,
    removals: usize,
    checkpoints: Checkpoints,
) -> bool {
    events <= MAX_PROVIDER_EVENTS
        && conversations <= MAX_DIRECTORY_ROWS
        && removals <= MAX_DIRECTORY_ROWS
        && checkpoints.fits()
}

/// The canonical stream may also prepend history invalidation and a directory event.
pub fn accepts_storage(id_bytes: usize, canonical_events: usize, checkpoints: Checkpoints) -> bool {
    (1..=MAX_ID_BYTES).contains(&id_bytes)
        && canonical_events <= MAX_PROVIDER_EVENTS + 2
        && checkpoints.fits()
}

pub fn fits_projection(encoded_bytes: usize) -> bool {
    encoded_bytes <= MAX_PROJECTION_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_and_canonical_budgets_keep_distinct_boundaries() {
        let checkpoints = Checkpoints {
            previous_bytes: MAX_CHECKPOINT_BYTES,
            next_bytes: MAX_CHECKPOINT_BYTES,
        };
        assert!(accepts_ingress(256, 4096, 4096, checkpoints));
        assert!(!accepts_ingress(257, 0, 0, checkpoints));
        assert!(!accepts_ingress(1, 4097, 0, checkpoints));
        assert!(!accepts_ingress(1, 0, 4097, checkpoints));
        assert!(accepts_storage(128, 258, checkpoints));
        assert!(!accepts_storage(0, 0, checkpoints));
        assert!(!accepts_storage(129, 0, checkpoints));
        assert!(!accepts_storage(1, 259, checkpoints));
        let oversized = Checkpoints {
            next_bytes: MAX_CHECKPOINT_BYTES + 1,
            ..checkpoints
        };
        assert!(!accepts_ingress(0, 0, 0, oversized));
        assert!(!accepts_storage(1, 0, oversized));
        assert!(fits_projection(MAX_PROJECTION_BYTES));
        assert!(!fits_projection(MAX_PROJECTION_BYTES + 1));
    }
}
