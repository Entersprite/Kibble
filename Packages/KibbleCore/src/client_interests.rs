//! Admission and retirement rules for account-scoped client interests.

pub const LEASE_SECONDS: u32 = 60;
pub const FENCE_SECONDS: u32 = 120;
pub const TYPING_SECONDS: u32 = 6;

const MAX_ACTIVE_LEASES: usize = 64;
const MAX_RETAINED_SESSIONS: usize = 256;
const MAX_HINT_SCOPES: usize = 64;

pub fn next_revision(revision: u64) -> Option<u64> {
    revision.checked_add(1)
}

/// The same canonical positive wire counter is used for attachment
/// generations and per-scope hint sequence numbers.
pub fn stamp(raw: &[u8], deadline_remaining: f64) -> Option<u64> {
    if !(deadline_remaining > 0.0
        && deadline_remaining <= f64::from(LEASE_SECONDS)
        && matches!(raw.first(), Some(b'1'..=b'9')))
    {
        return None;
    }
    raw.iter().try_fold(0u64, |counter, &byte| match byte {
        b'0'..=b'9' => counter.checked_mul(10)?.checked_add(u64::from(byte - b'0')),
        _ => None,
    })
}

#[derive(Clone, Copy)]
pub struct Slot {
    pub generation: u64,
    pub has_lease: bool,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attach {
    Install = 0,
    Replace = 1,
    Renew = 2,
    Expired = 3,
    Overloaded = 4,
}

pub fn attach(generation: u64, existing: Option<Slot>, retained: usize, leased: usize) -> Attach {
    if let Some(slot) = existing {
        match generation.cmp(&slot.generation) {
            core::cmp::Ordering::Less => return Attach::Expired,
            core::cmp::Ordering::Equal => {
                return if slot.has_lease {
                    Attach::Renew
                } else {
                    Attach::Expired
                };
            }
            core::cmp::Ordering::Greater if slot.has_lease => return Attach::Replace,
            core::cmp::Ordering::Greater => {}
        }
    } else if retained >= MAX_RETAINED_SESSIONS {
        return Attach::Overloaded;
    }
    if leased >= MAX_ACTIVE_LEASES {
        Attach::Overloaded
    } else {
        Attach::Install
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Expiry {
    pub retire_lease: bool,
    pub forget_session: bool,
}

/// Clock comparisons come from the runtime's monotonic clock. A live lease
/// protects its generation even if a supplied fence deadline has elapsed.
pub fn expiry(has_lease: bool, lease_elapsed: bool, fence_elapsed: bool) -> Expiry {
    let retire_lease = has_lease && lease_elapsed;
    Expiry {
        retire_lease,
        forget_session: (!has_lease || retire_lease) && fence_elapsed,
    }
}

#[derive(Clone, Copy)]
pub struct PreviousHint {
    pub sequence: u64,
    pub same_command: bool,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hint {
    Apply = 0,
    Ignore = 1,
    Conflict = 2,
    Overloaded = 3,
}

pub fn hint(sequence: u64, previous: Option<PreviousHint>, scopes: usize) -> Hint {
    if let Some(previous) = previous {
        return match sequence.cmp(&previous.sequence) {
            core::cmp::Ordering::Less => Hint::Ignore,
            core::cmp::Ordering::Equal if previous.same_command => Hint::Ignore,
            core::cmp::Ordering::Equal => Hint::Conflict,
            core::cmp::Ordering::Greater => Hint::Apply,
        };
    }
    if scopes >= MAX_HINT_SCOPES {
        Hint::Overloaded
    } else {
        Hint::Apply
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_exact_and_require_a_current_deadline() {
        assert_eq!(stamp(b"18446744073709551615", 60.0), Some(u64::MAX));
        for raw in [
            &b""[..],
            b"0",
            b"+1",
            b"01",
            b"1 ",
            b"18446744073709551616",
            "１".as_bytes(),
        ] {
            assert_eq!(stamp(raw, 1.0), None);
        }
        for deadline in [0.0, -1.0, 60.001, f64::NAN, f64::INFINITY] {
            assert_eq!(stamp(b"1", deadline), None);
        }
    }

    #[test]
    fn renewal_and_replacement_keep_their_slot_at_capacity() {
        let active = Slot {
            generation: 7,
            has_lease: true,
        };
        let retired = Slot {
            has_lease: false,
            ..active
        };
        assert_eq!(attach(6, Some(active), 256, 64), Attach::Expired);
        assert_eq!(attach(7, Some(active), 256, 64), Attach::Renew);
        assert_eq!(attach(8, Some(active), 256, 64), Attach::Replace);
        assert_eq!(attach(7, Some(retired), 256, 0), Attach::Expired);
        assert_eq!(attach(8, Some(retired), 256, 64), Attach::Overloaded);
        assert_eq!(attach(8, Some(retired), 256, 63), Attach::Install);
        assert_eq!(attach(1, None, 256, 0), Attach::Overloaded);
        assert_eq!(attach(1, None, 255, 63), Attach::Install);
    }

    #[test]
    fn lease_retirement_keeps_the_generation_until_its_fence_elapses() {
        assert_eq!(
            expiry(true, true, false),
            Expiry {
                retire_lease: true,
                forget_session: false
            }
        );
        assert_eq!(
            expiry(true, false, true),
            Expiry {
                retire_lease: false,
                forget_session: false
            }
        );
        assert_eq!(
            expiry(true, true, true),
            Expiry {
                retire_lease: true,
                forget_session: true
            }
        );
        assert_eq!(
            expiry(false, false, true),
            Expiry {
                retire_lease: false,
                forget_session: true
            }
        );
        assert_eq!(next_revision(u64::MAX - 1), Some(u64::MAX));
        assert_eq!(next_revision(u64::MAX), None);
    }

    #[test]
    fn hint_duplicates_and_conflicts_precede_the_distinct_scope_budget() {
        let same = PreviousHint {
            sequence: 9,
            same_command: true,
        };
        let different = PreviousHint {
            same_command: false,
            ..same
        };
        assert_eq!(hint(8, Some(different), 64), Hint::Ignore);
        assert_eq!(hint(9, Some(same), 64), Hint::Ignore);
        assert_eq!(hint(9, Some(different), 64), Hint::Conflict);
        assert_eq!(hint(10, Some(different), 64), Hint::Apply);
        assert_eq!(hint(1, None, 64), Hint::Overloaded);
        assert_eq!(hint(1, None, 63), Hint::Apply);
    }
}
