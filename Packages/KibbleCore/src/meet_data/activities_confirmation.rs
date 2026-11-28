//! Evaluate requested activity changes against the latest accepted observations.

use crate::meet_data::{numeric, payload, repeated, valid};

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Rule {
    Artifact = 1,
    Attendance,
    CreatePoll,
    AskQuestion,
    SharePollResults,
    ClosePoll,
    VotePoll,
    AnswerQuestion,
    VoteQuestion,
    CreateRooms,
    OpenRooms,
    AssignRoom,
}

impl Rule {
    #[cfg(feature = "provider-ffi")]
    pub(crate) fn from_code(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Artifact,
            2 => Self::Attendance,
            3 => Self::CreatePoll,
            4 => Self::AskQuestion,
            5 => Self::SharePollResults,
            6 => Self::ClosePoll,
            7 => Self::VotePoll,
            8 => Self::AnswerQuestion,
            9 => Self::VoteQuestion,
            10 => Self::CreateRooms,
            11 => Self::OpenRooms,
            12 => Self::AssignRoom,
            _ => return None,
        })
    }
}

pub fn confirms(rule: Rule, expectation: &[u8], report: &[u8]) -> bool {
    if valid(expectation).is_err() || valid(report).is_err() {
        return false;
    }
    let enabled = state(expectation) == Some(1);
    let expected_text = text(expectation);
    let rows = || repeated(report, 1);
    let first = || rows().next();
    let addressed = || rows().find(|row| flag(row, 5));
    let fresh = |row: &[u8]| !flag(row, 6);
    let values = |record| repeated(record, 4);
    match rule {
        Rule::Artifact => first().is_some_and(|row| {
            let phase = state(row);
            let matches_phase = if enabled {
                matches!(phase, Some(1 | 2))
            } else {
                phase == Some(3)
            };
            matches_phase && (expected_text.is_none() || text(row) == expected_text)
        }),
        Rule::Attendance => first().and_then(state) == Some(u64::from(enabled)),
        Rule::CreatePoll => rows().any(|row| {
            fresh(row) && text(row) == expected_text && values(row).eq(values(expectation))
        }),
        Rule::AskQuestion => rows().any(|row| fresh(row) && text(row) == expected_text),
        Rule::SharePollResults | Rule::VoteQuestion => {
            addressed().and_then(state) == Some(u64::from(enabled))
        }
        Rule::ClosePoll => addressed().and_then(state) == Some(0),
        Rule::VotePoll => addressed().is_some_and(|row| values(row).eq(values(expectation))),
        Rule::AnswerQuestion => addressed().and_then(state) == Some(1),
        Rule::CreateRooms => values(expectation).all(|title| {
            rows().any(|room| fresh(room) && state(room) == Some(1) && text(room) == Some(title))
        }),
        Rule::OpenRooms => {
            first().is_some() && rows().all(|room| state(room) == Some(u64::from(enabled)))
        }
        Rule::AssignRoom => addressed().is_some_and(|room| {
            values(room).all(|person| values(expectation).any(|value| value == person))
                && values(expectation).all(|person| values(room).any(|value| value == person))
        }),
    }
}

fn state(data: &[u8]) -> Option<u64> {
    numeric(data, 2).ok().flatten()
}

fn text(data: &[u8]) -> Option<&[u8]> {
    payload(data, 1).ok().flatten()
}

fn flag(data: &[u8], tag: u64) -> bool {
    numeric(data, tag) == Ok(Some(1))
}
