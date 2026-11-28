/// A work lane's total and background occupancy.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Usage {
    pub active: usize,
    pub background: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Limits {
    total: usize,
    per_owner: usize,
    interactive_reserve: usize,
    maximum_bypasses: usize,
}

#[derive(Clone, Copy)]
pub struct Waiter {
    pub owner: Usage,
    pub interactive: bool,
    pub bypasses: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Admission {
    pub index: usize,
    pub interactive: bool,
    /// Charge only a background waiter that could have started and arrived first.
    pub bypassed: Option<usize>,
}

impl Limits {
    pub fn new(total: usize, per_owner: usize, reserve: usize, maximum_bypasses: usize) -> Self {
        let total = total.max(1);
        let per_owner = per_owner.max(1);
        Self {
            total,
            per_owner,
            interactive_reserve: reserve.min(total - 1).min(per_owner - 1),
            maximum_bypasses,
        }
    }

    pub fn admits(self, overall: Usage, owner: Usage, interactive: bool) -> bool {
        overall.active < self.total
            && owner.active < self.per_owner
            && (interactive
                || (overall.background < self.total.saturating_sub(self.interactive_reserve)
                    && owner.background < self.per_owner.saturating_sub(self.interactive_reserve)))
    }

    /// Selects one queued operation. `waiters` yields the current urgency when
    /// an entry is examined, so an existing queued read can become interactive.
    /// Entries that cannot start do not block eligible owners or incur bypasses.
    pub fn next(
        self,
        overall: Usage,
        waiters: impl IntoIterator<Item = Option<Waiter>>,
    ) -> Option<Admission> {
        if overall.active >= self.total {
            return None;
        }
        let mut urgent = None;
        let mut background = None;
        for (index, entry) in waiters.into_iter().enumerate() {
            let Some(entry) = entry else { continue };
            if entry.interactive {
                if urgent.is_none() && self.admits(overall, entry.owner, true) {
                    urgent = Some(index);
                }
            } else if background.is_none() && self.admits(overall, entry.owner, false) {
                background = Some((index, entry.bypasses));
            }
            if urgent.is_some() && background.is_some() {
                break;
            }
        }

        match (urgent, background) {
            (Some(index), None) => Some(Admission {
                index,
                interactive: true,
                bypassed: None,
            }),
            (Some(index), Some((earlier, bypasses)))
                if index < earlier || bypasses < self.maximum_bypasses =>
            {
                Some(Admission {
                    index,
                    interactive: true,
                    bypassed: (earlier < index).then_some(earlier),
                })
            }
            (_, Some((index, _))) => Some(Admission {
                index,
                interactive: false,
                bypassed: None,
            }),
            (None, None) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiter(interactive: bool, bypasses: usize) -> Option<Waiter> {
        Some(Waiter {
            owner: Usage::default(),
            interactive,
            bypasses,
        })
    }

    #[test]
    fn reserves_interactive_capacity_at_both_limits() {
        let limits = Limits::new(4, 2, 7, 4);
        let global = Usage {
            active: 3,
            background: 3,
        };
        let owner = Usage {
            active: 1,
            background: 1,
        };
        assert!(limits.admits(global, owner, true));
        assert!(!limits.admits(global, Usage::default(), false));
        assert!(!limits.admits(Usage::default(), owner, false));
        assert!(!limits.admits(
            global,
            Usage {
                active: 2,
                background: 0
            },
            true
        ));
        assert!(Limits::new(0, 0, 99, 0).admits(Usage::default(), Usage::default(), false));
    }

    #[test]
    fn only_eligible_earlier_background_work_is_charged_for_a_bypass() {
        let limits = Limits::new(3, 1, 0, 2);
        let blocked = Some(Waiter {
            owner: Usage {
                active: 1,
                background: 1,
            },
            interactive: false,
            bypasses: 0,
        });
        let usage = Usage {
            active: 1,
            background: 1,
        };
        assert_eq!(
            limits.next(usage, [blocked, None, waiter(false, 1), waiter(true, 0)]),
            Some(Admission {
                index: 3,
                interactive: true,
                bypassed: Some(2)
            })
        );
        assert_eq!(
            limits.next(usage, [blocked, waiter(false, 2), waiter(true, 0)]),
            Some(Admission {
                index: 1,
                interactive: false,
                bypassed: None
            })
        );
        assert_eq!(
            limits.next(usage, [blocked, waiter(true, 0), waiter(false, 0)]),
            Some(Admission {
                index: 1,
                interactive: true,
                bypassed: None
            })
        );
    }

    #[test]
    fn promotion_can_claim_a_reserve_and_a_full_lane_does_not_inspect_waiters() {
        let limits = Limits::new(2, 2, 1, 4);
        let usage = Usage {
            active: 1,
            background: 1,
        };
        assert_eq!(limits.next(usage, [waiter(false, 0)]), None);
        assert_eq!(
            limits.next(usage, [waiter(true, 0)]),
            Some(Admission {
                index: 0,
                interactive: true,
                bypassed: None
            })
        );
        let full = Usage {
            active: 2,
            background: 1,
        };
        assert_eq!(
            limits.next(full, core::iter::from_fn(|| unreachable!())),
            None
        );
    }
}
