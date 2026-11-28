use super::{display_text, in_space, message, number};
use crate::meet_data::{caption, chat, dcrpc, repeated};

#[derive(Clone, Copy)]
pub struct Series<'a> {
    pub name: Option<&'a str>,
    pub accepting: bool,
    pub anonymous: bool,
}

pub fn series(row: &[u8]) -> Series<'_> {
    Series {
        name: display_text(row, 1),
        accepting: number(row, 2) == Some(1),
        anonymous: number(row, 4) == Some(1),
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Phase {
    Unknown,
    Starting,
    Active,
    Stopped,
    Preconfigured,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Issue {
    None,
    ParticipantCompatibility,
    InitializationFailed,
}

pub struct Artifact<'a> {
    pub kind: u8,
    pub phase: Phase,
    pub issue: Issue,
    pub session: Option<&'a str>,
    pub language: Option<&'a str>,
}

pub fn visit_space(data: &[u8], mut visit: impl FnMut(Artifact<'_>)) -> Option<(bool, bool)> {
    let info = message(data, 6)?;
    for (kind, field) in [(1, 20), (2, 17), (3, 29)] {
        let row = message(info, field);
        let state = row.and_then(|row| message(row, 2));
        let phase = if row.is_none() {
            Phase::Stopped
        } else {
            match state.and_then(|state| number(state, 1)) {
                Some(1) => Phase::Starting,
                Some(2) => Phase::Active,
                Some(3) => Phase::Stopped,
                Some(4) => Phase::Preconfigured,
                _ => Phase::Unknown,
            }
        };
        let issue = state.map_or(Issue::None, |state| artifact_issue(phase, state));
        let language = if kind == 1 && matches!(phase, Phase::Starting | Phase::Active) {
            row.and_then(recording_language)
        } else {
            None
        };
        visit(Artifact {
            kind,
            phase,
            issue,
            language,
            session: row.and_then(|row| display_text(row, 1)),
        });
    }
    let settings = message(info, 11)?;
    Some((
        number(settings, 4).unwrap_or_default() != 0,
        number(settings, 2) == Some(1),
    ))
}

fn artifact_issue(phase: Phase, state: &[u8]) -> Issue {
    match phase {
        Phase::Starting
            if message(state, 5).is_some_and(|ack| {
                number(ack, 2) == Some(1) && repeated(ack, 1).any(|row| !row.is_empty())
            }) =>
        {
            Issue::ParticipantCompatibility
        }
        Phase::Stopped if number(state, 2) == Some(2) => Issue::InitializationFailed,
        _ => Issue::None,
    }
}

pub fn recording_language(session: &[u8]) -> Option<&str> {
    if number(session, 4) != Some(1) {
        return None;
    }
    let language = dcrpc::text(message(message(session, 2)?, 6)?, 1).ok()?;
    caption::language(language).then_some(language)
}

#[derive(Clone, Copy)]
pub struct PollOption<'a> {
    pub label: &'a str,
    pub votes: u64,
    pub selected: bool,
}

pub struct Poll<'a> {
    pub name: &'a str,
    pub question: &'a str,
    pub open: bool,
    pub visible: Option<bool>,
    options: [Option<PollOption<'a>>; 10],
}

impl<'a> Poll<'a> {
    pub fn options(&self) -> impl Iterator<Item = PollOption<'a>> + '_ {
        self.options.iter().flatten().copied()
    }
}

pub fn poll<'a>(row: &'a [u8], series: &str) -> Option<Poll<'a>> {
    let name = display_text(row, 1)?;
    if !in_space(name, series) {
        return None;
    }
    let question = message(repeated(row, 4).next()?, 1)?;
    let title = display_text(question, 1)?;
    let mut options = [None; 10];
    let mut count = 0;
    for option in repeated(question, 2) {
        let label =
            display_text(option, 1).filter(|label| !label.is_empty() && label.len() <= 1000)?;
        let votes = message(option, 2);
        *options.get_mut(count)? = Some(PollOption {
            label,
            votes: votes.and_then(|votes| number(votes, 1)).unwrap_or_default(),
            selected: votes.and_then(|votes| number(votes, 2)) == Some(1),
        });
        count += 1;
    }
    if count < 2 {
        return None;
    }
    let visible = match number(row, 5) {
        Some(1) => Some(true),
        Some(2) => Some(false),
        _ => None,
    };
    Some(Poll {
        name,
        question: title,
        open: number(row, 3) == Some(2),
        visible,
        options,
    })
}

pub struct Question<'a> {
    pub name: &'a str,
    pub text: &'a str,
    pub votes: u64,
    pub voted: bool,
    pub answered: bool,
}

pub fn question<'a>(row: &'a [u8], series: &str) -> Option<Question<'a>> {
    let name = display_text(row, 1)?;
    if number(row, 6) != Some(1) || !in_space(name, series) {
        return None;
    }
    Some(Question {
        name,
        text: display_text(row, 4)?,
        votes: message(row, 9)
            .and_then(|votes| number(votes, 1))
            .unwrap_or_default(),
        voted: number(row, 10) == Some(1),
        answered: number(row, 7) == Some(2),
    })
}

pub struct Person<'a> {
    pub name: &'a str,
    pub title: Option<&'a str>,
    pub assigned_room: Option<&'a str>,
}

pub fn person(row: &[u8]) -> Option<Person<'_>> {
    Some(Person {
        name: display_text(row, 1)?,
        title: message(row, 3).and_then(|profile| display_text(profile, 1)),
        assigned_room: display_text(row, 4),
    })
}

pub struct Room<'a> {
    pub name: &'a str,
    pub title: &'a str,
    pub code: Option<&'a str>,
    pub open: bool,
}

pub fn visit_rooms(data: &[u8], mut visit: impl FnMut(Room<'_>)) -> u64 {
    let status = number(data, 2).unwrap_or_default();
    for row in repeated(data, 4) {
        if number(row, 5) == Some(1) {
            continue;
        }
        let (Some(name), Some(title)) = (display_text(row, 1), display_text(row, 3)) else {
            continue;
        };
        visit(Room {
            name,
            title,
            code: message(row, 2).and_then(|room| display_text(room, 1)),
            open: status == 2,
        });
    }
    status
}

pub struct MeetingMessage<'a> {
    pub name: &'a str,
    pub text: &'a str,
    pub device: Option<&'a str>,
    pub timestamp: Option<(u64, u64)>,
    pub pinned: Option<bool>,
}

pub fn public_message(row: &[u8]) -> Option<MeetingMessage<'_>> {
    if !chat::public_text(row) {
        return None;
    }
    Some(MeetingMessage {
        name: display_text(row, 1)?,
        text: display_text(message(row, 5)?, 1)?,
        device: display_text(row, 2),
        timestamp: chat::timestamp(row),
        pinned: chat::public_pin(row),
    })
}
