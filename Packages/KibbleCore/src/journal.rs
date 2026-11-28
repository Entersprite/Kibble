//! Cursor and page limits for the account journal. The storage host acquires
//! these facts in the same transaction used for the projection and page reads.

pub(crate) const MAXIMUM_EVENTS: i64 = 256;
const MAXIMUM_REPLAY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Replay {
    pub after: u64,
    pub limit: usize,
}

/// `cursor` carries a sequence only after account and stream identity match.
pub fn plan_replay(
    cursor: Option<u64>,
    checkpoint: u64,
    first_retained: Option<i64>,
    requested_limit: i64,
) -> Option<Replay> {
    let after = cursor?;
    let earliest = first_retained.map_or(checkpoint, |first| first.saturating_sub(1).max(0) as u64);
    if after < earliest || after > checkpoint {
        return None;
    }
    Some(Replay {
        after,
        limit: requested_limit.clamp(1, MAXIMUM_EVENTS) as usize,
    })
}

/// The first row always makes progress. The append boundary independently
/// bounds each row, so later rows are where the total replay budget applies.
pub fn fits_page(row_count: usize, used: usize, candidate: usize) -> bool {
    row_count == 0 || candidate <= MAXIMUM_REPLAY_BYTES.saturating_sub(used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_current_retained_cursors_replay() {
        assert_eq!(plan_replay(None, 5, Some(4), 5), None);
        assert_eq!(plan_replay(Some(2), 5, Some(4), 5), None);
        assert_eq!(plan_replay(Some(6), 5, Some(4), 5), None);
        assert_eq!(
            plan_replay(Some(3), 5, Some(4), 0),
            Some(Replay { after: 3, limit: 1 })
        );
        assert_eq!(
            plan_replay(Some(5), 5, Some(4), 500),
            Some(Replay {
                after: 5,
                limit: 256
            })
        );
    }

    #[test]
    fn empty_journal_accepts_its_checkpoint_at_the_sequence_ceiling() {
        let end = i64::MAX as u64;
        assert_eq!(plan_replay(Some(end - 1), end, None, 1), None);
        assert_eq!(
            plan_replay(Some(end), end, None, 1),
            Some(Replay {
                after: end,
                limit: 1
            })
        );
    }

    #[test]
    fn replay_page_reserves_progress_and_respects_the_exact_byte_limit() {
        assert!(fits_page(0, 0, MAXIMUM_REPLAY_BYTES + 1));
        assert!(fits_page(1, MAXIMUM_REPLAY_BYTES - 1, 1));
        assert!(!fits_page(1, MAXIMUM_REPLAY_BYTES - 1, 2));
        assert!(!fits_page(1, 1, usize::MAX));
    }
}
