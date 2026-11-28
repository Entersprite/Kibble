//! Hosted activity writes use collection resources observed by the same call.

use super::{
    MALFORMED, RpcError, append_text, bytes, checked_fields, decode, field, number, scalar, text,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};
use uuid::Uuid;

mod settings;

const SPACE: &str = "MeetingSpaceService/UpdateMeetingSpace";
const CREATE_POLL: &str = "MeetingPollService/CreatePoll";
const UPDATE_POLL: &str = "MeetingPollService/UpdatePoll";
const VOTE_POLL: &str = "MeetingPollService/SubmitPollAnswer";
const CREATE_QUESTION: &str = "MeetingQuestionService/CreateQuestion";
const VOTE_QUESTION: &str = "MeetingQuestionService/CastQuestionVote";
const ANSWER_QUESTION: &str = "MeetingQuestionService/UpdateQuestion";
const INITIALIZE_ROOMS: &str = "MeetingBreakoutStateService/InitializeBreakoutState";
const CONFIGURE_ROOMS: &str = "MeetingBreakoutStateService/ConfigureBreakoutSessions";
const RAISE_HAND: &str = "MeetingHandRaiseService/CreateHandRaise";
const LOWER_HAND: &str = "MeetingHandRaiseService/DeleteHandRaise";
const CLEAR_HANDS: &str = "MeetingHandRaiseService/ClearHandRaises";

#[derive(Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum Command {
    Artifact {
        kind: settings::Artifact,
        start: bool,
        session: Option<String>,
        #[serde(rename = "requestID")]
        request_id: Uuid,
        caption_language: Option<String>,
    },
    Attendance {
        enabled: bool,
        #[serde(rename = "requestID")]
        request_id: Uuid,
    },
    HostSetting {
        setting: settings::HostSetting,
        enabled: bool,
        #[serde(rename = "requestID")]
        request_id: Uuid,
    },
    MeetingAccess {
        preset: settings::Preset,
        #[serde(rename = "requestID")]
        request_id: Uuid,
    },
    CreatePoll {
        parent: String,
        title: String,
        options: Vec<String>,
        sequence: u64,
    },
    UpdatePoll {
        name: String,
        open: Option<bool>,
        results_visible: Option<bool>,
    },
    VotePoll {
        name: String,
        option: String,
    },
    CreateQuestion {
        parent: String,
        text: String,
        anonymous: bool,
        sequence: u64,
    },
    VoteQuestion {
        name: String,
        voted: bool,
    },
    AnswerQuestion {
        name: String,
    },
    InitializeRooms {},
    ConfigureRooms {
        open: bool,
        names: Vec<String>,
        sequence: u64,
    },
    AssignRoom {
        room: String,
        people: Vec<String>,
        unassigning: Vec<String>,
    },
    RaiseHand {},
    LowerHand {
        name: String,
    },
    ClearHands {},
}

impl Command {
    pub(super) fn method(&self) -> &'static str {
        match self {
            Self::Artifact { .. }
            | Self::Attendance { .. }
            | Self::HostSetting { .. }
            | Self::MeetingAccess { .. } => SPACE,
            Self::CreatePoll { .. } => CREATE_POLL,
            Self::UpdatePoll { .. } => UPDATE_POLL,
            Self::VotePoll { .. } => VOTE_POLL,
            Self::CreateQuestion { .. } => CREATE_QUESTION,
            Self::VoteQuestion { .. } => VOTE_QUESTION,
            Self::AnswerQuestion { .. } => ANSWER_QUESTION,
            Self::InitializeRooms {} => INITIALIZE_ROOMS,
            Self::ConfigureRooms { .. } | Self::AssignRoom { .. } => CONFIGURE_ROOMS,
            Self::RaiseHand {} => RAISE_HAND,
            Self::LowerHand { .. } => LOWER_HAND,
            Self::ClearHands {} => CLEAR_HANDS,
        }
    }

    pub(super) fn requires_typed(method: &str) -> bool {
        matches!(
            method,
            SPACE
                | CREATE_POLL
                | UPDATE_POLL
                | VOTE_POLL
                | CREATE_QUESTION
                | VOTE_QUESTION
                | ANSWER_QUESTION
                | INITIALIZE_ROOMS
                | CONFIGURE_ROOMS
                | RAISE_HAND
                | LOWER_HAND
                | CLEAR_HANDS
        )
    }

    fn request_id(&self) -> Option<Uuid> {
        match *self {
            Self::Artifact { request_id, .. }
            | Self::Attendance { request_id, .. }
            | Self::HostSetting { request_id, .. }
            | Self::MeetingAccess { request_id, .. } => Some(request_id),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    collections: BTreeMap<u64, Collection>,
    used_requests: BTreeSet<Uuid>,
}

#[derive(Default)]
struct Collection {
    version: Option<u64>,
    rows: Option<Vec<Vec<u8>>>,
}

pub(super) struct Actor<'a> {
    pub name: &'a str,
    pub role: Option<u64>,
    pub roster: Option<&'a super::moderation::Roster>,
}

impl Actor<'_> {
    fn can_manage(&self) -> bool {
        matches!(self.role, Some(1 | 5))
    }
}

pub(super) enum Receipt {
    Activity,
    RaisedHand(String),
}

impl Receipt {
    pub(super) fn confirm(&self, space: &str, body: &[u8]) -> Result<(), RpcError> {
        let decoded = decode(body)?;
        checked_fields(&decoded)?;
        if let Self::RaisedHand(actor) = self {
            let name = text(&decoded, 1)?.ok_or(MALFORMED)?;
            if !in_space(name, space) || text(&decoded, 4)?.is_some_and(|name| name != actor) {
                return Err(MALFORMED);
            }
        }
        Ok(())
    }
}

impl State {
    pub(super) fn observe(&mut self, space: &str, request: &[u8], body: &[u8]) {
        for tag in [1, 4, 5, 6, 7, 8, 9, 10] {
            if field(request, tag + 1) != Ok(Some(&[])) {
                continue;
            }
            let collection = self.collections.entry(tag).or_default();
            match super::full_collection(body, tag) {
                Ok(Some(full)) => {
                    let Ok(version) = super::collection_version(full) else {
                        collection.rows = None;
                        continue;
                    };
                    if !crate::meet_data::activities::accepts_version(collection.version, version) {
                        continue;
                    }
                    let read = read_rows(full, tag, space).ok();
                    if collection.version == Some(version) {
                        if collection.rows != read {
                            collection.rows = None;
                        }
                    } else {
                        collection.version = Some(version);
                        collection.rows = read;
                    }
                }
                Ok(None) => {}
                Err(_) => collection.rows = None,
            }
        }
    }

    fn rows(&self, tag: u64) -> Option<&[Vec<u8>]> {
        self.collections.get(&tag)?.rows.as_deref()
    }

    fn row(&self, tag: u64, name: &str) -> Option<&[u8]> {
        find_row(self.rows(tag)?, name)
    }

    fn series(&self, tag: u64) -> Option<&[u8]> {
        self.rows(tag)?.first().map(Vec::as_slice)
    }

    pub(super) fn prepare(
        &mut self,
        command: &Command,
        space: &str,
        actor: Actor<'_>,
    ) -> Option<(Receipt, Vec<u8>)> {
        let request = command.request_id();
        if request.is_some_and(|request| {
            request.is_nil()
                || self.used_requests.len() >= 4096
                || self.used_requests.contains(&request)
        }) {
            return None;
        }
        let mut receipt = Receipt::Activity;
        let body = match command {
            Command::Artifact {
                kind,
                start,
                session,
                request_id,
                caption_language,
            } => {
                let current = self.row(1, space)?;
                settings::artifact(
                    space,
                    current,
                    *kind,
                    *start,
                    session.as_deref(),
                    *request_id,
                    caption_language.as_deref(),
                )?
            }
            Command::Attendance {
                enabled,
                request_id,
            } => {
                self.row(1, space)?;
                settings::attendance(space, *enabled, *request_id)
            }
            Command::HostSetting {
                setting,
                enabled,
                request_id,
            } => {
                actor.can_manage().then_some(())?;
                let current = self.row(1, space)?;
                settings::host_setting(
                    space,
                    current,
                    actor.role == Some(1),
                    *setting,
                    *enabled,
                    *request_id,
                )?
            }
            Command::MeetingAccess { preset, request_id } => {
                (actor.role == Some(1)).then_some(())?;
                settings::access(space, self.row(1, space)?, *preset, *request_id)?
            }
            Command::CreatePoll {
                parent,
                title,
                options,
                sequence,
            } => {
                self.rows(4)?;
                exact_series(self.series(5)?, parent)?;
                create_poll(parent, title, options, *sequence)?
            }
            Command::UpdatePoll {
                name,
                open,
                results_visible,
            } => update_poll(
                self.scoped_child(4, 5, name)?,
                name,
                *open,
                *results_visible,
            )?,
            Command::VotePoll { name, option } => {
                vote_poll(self.scoped_child(4, 5, name)?, name, option)?
            }
            Command::CreateQuestion {
                parent,
                text,
                anonymous,
                sequence,
            } => {
                self.rows(6)?;
                let series = self.series(7)?;
                exact_series(series, parent)?;
                (!anonymous || scalar(series, 4) == Ok(Some(1))).then_some(())?;
                create_question(parent, text, *anonymous, *sequence)?
            }
            Command::VoteQuestion { name, voted } => {
                question_visible(self.scoped_child(6, 7, name)?)?;
                let mut body = named(name);
                number(&mut body, 2, if *voted { 1 } else { 2 });
                body
            }
            Command::AnswerQuestion { name } => answer_question(self.scoped_child(6, 7, name)?)?,
            Command::InitializeRooms {} => {
                self.rows(8)?;
                named(space)
            }
            Command::ConfigureRooms {
                open,
                names,
                sequence,
            } => {
                self.rows(8)?;
                configure_rooms(space, *open, names, *sequence)?
            }
            Command::AssignRoom {
                room,
                people,
                unassigning,
            } => {
                let state = self.rows(8)?.first()?;
                let rooms = repeated(state, 4, 100).ok()?;
                let addressed = rooms
                    .iter()
                    .find(|row| text(row, 1) == Ok(Some(room.as_str())))?;
                if scalar(addressed, 5).ok()? == Some(1) {
                    return None;
                }
                let roster = self.rows(9)?;
                assign_room(space, room, people, unassigning, roster)?
            }
            Command::RaiseHand {} => {
                let hands = self.rows(10)?;
                if hands
                    .iter()
                    .any(|hand| text(hand, 4) == Ok(Some(actor.name)) && hand_raised(hand))
                {
                    return None;
                }
                receipt = Receipt::RaisedHand(actor.name.into());
                let mut body = named(space);
                bytes(&mut body, 2, &[]);
                body
            }
            Command::LowerHand { name } => {
                let hand = self.row(10, name)?;
                let target = text(hand, 4).ok()??;
                if !hand_raised(hand)
                    || (target != actor.name
                        && !(actor.can_manage()
                            && actor.roster.is_some_and(|rows| rows.joined_primary(target))))
                {
                    return None;
                }
                named(name)
            }
            Command::ClearHands {} => {
                actor.can_manage().then_some(())?;
                self.rows(10)?
                    .iter()
                    .any(|hand| hand_raised(hand))
                    .then_some(())?;
                named(space)
            }
        };
        if let Some(request) = request {
            self.used_requests.insert(request);
        }
        Some((receipt, body))
    }

    fn scoped_child(&self, rows: u64, series: u64, name: &str) -> Option<&[u8]> {
        let parent = text(self.series(series)?, 1).ok()??;
        name.strip_prefix(parent)?.strip_prefix('/')?;
        self.row(rows, name)
    }
}

fn read_rows(full: &[u8], tag: u64, space: &str) -> Result<Vec<Vec<u8>>, RpcError> {
    let rows = repeated(full, 2, 256)?;
    let mut seen = BTreeSet::new();
    if tag == 1 {
        if rows.len() != 1 || text(rows[0], 1)? != Some(space) {
            return Err(MALFORMED);
        }
    } else if tag == 8 {
        if rows.len() > 1 {
            return Err(MALFORMED);
        }
        if let Some(row) = rows.first() {
            for room in repeated(row, 4, 100)? {
                let name = text(room, 1)?.ok_or(MALFORMED)?;
                if !(in_space(name, space) || (name.len() == 36 && Uuid::parse_str(name).is_ok()))
                    || !seen.insert(name)
                {
                    return Err(MALFORMED);
                }
            }
        }
    } else {
        let mut devices = BTreeSet::new();
        for row in &rows {
            let name = text(row, 1)?.ok_or(MALFORMED)?;
            if !(in_space(name, space) || crate::meet_data::activities::global_resource(name, tag))
                || !seen.insert(name)
            {
                return Err(MALFORMED);
            }
            if tag == 10 {
                let device = text(row, 4)?.ok_or(MALFORMED)?;
                if !super::valid_device(device, space) || !devices.insert(device) {
                    return Err(MALFORMED);
                }
            }
        }
    }
    Ok(rows.into_iter().map(<[u8]>::to_vec).collect())
}

fn exact_series(current: &[u8], addressed: &str) -> Option<()> {
    (text(current, 1) == Ok(Some(addressed)) && scalar(current, 2) == Ok(Some(1))).then_some(())
}

fn create_poll(parent: &str, title: &str, options: &[String], sequence: u64) -> Option<Vec<u8>> {
    if !(2..=10).contains(&options.len()) || !allowed_text(title, 1000) {
        return None;
    }
    let mut question = named(title);
    for option in options {
        allowed_text(option, 1000).then_some(())?;
        bytes(&mut question, 2, &named(option));
    }
    let mut wrapper = Vec::new();
    bytes(&mut wrapper, 1, &question);
    let mut value = Vec::new();
    for (tag, value_number) in [(2, sequence), (3, 2), (5, 2), (6, 1), (7, 1)] {
        number(&mut value, tag, value_number);
    }
    bytes(&mut value, 4, &wrapper);
    Some(create(parent, &value))
}

fn update_poll(
    current: &[u8],
    name: &str,
    open: Option<bool>,
    visible: Option<bool>,
) -> Option<Vec<u8>> {
    let state = scalar(current, 3).ok()??;
    let visibility = scalar(current, 5).ok()??;
    let anonymity = scalar(current, 6).ok()??;
    if !(1..=3).contains(&state) || !(1..=2).contains(&visibility) || !(1..=2).contains(&anonymity)
    {
        return None;
    }
    let mut poll = named(name);
    number(
        &mut poll,
        3,
        open.map_or(state, |open| if open { 2 } else { 3 }),
    );
    number(
        &mut poll,
        5,
        visible.map_or(visibility, |visible| if visible { 1 } else { 2 }),
    );
    number(&mut poll, 6, anonymity);
    if let Some(option) = scalar(current, 7).ok()? {
        (option <= 1).then_some(())?;
        number(&mut poll, 7, option);
    }
    for question in repeated(current, 4, 256).ok()? {
        bytes(&mut poll, 4, question);
    }
    let mut body = Vec::new();
    bytes(&mut body, 1, &poll);
    Some(body)
}

fn vote_poll(row: &[u8], name: &str, option: &str) -> Option<Vec<u8>> {
    if !allowed_text(option, 1000) || scalar(row, 3) != Ok(Some(2)) {
        return None;
    }
    let items = repeated(row, 4, 256).ok()?;
    let question = field(items.first()?, 1).ok()??;
    let options = repeated(question, 2, 10).ok()?;
    options
        .iter()
        .any(|choice| field(choice, 1) == Ok(Some(option.as_bytes())))
        .then_some(())?;
    Some(create(name, &named(option)))
}

fn create_question(parent: &str, content: &str, anonymous: bool, sequence: u64) -> Option<Vec<u8>> {
    allowed_text(content, 4000).then_some(())?;
    let mut value = Vec::new();
    number(&mut value, 2, sequence);
    append_text(&mut value, 4, content);
    number(&mut value, 6, 1);
    number(&mut value, 7, 1);
    number(&mut value, 11, u64::from(anonymous));
    Some(create(parent, &value))
}

fn question_visible(row: &[u8]) -> Option<()> {
    (scalar(row, 6) == Ok(Some(1))).then_some(())
}

fn answer_question(mut current: &[u8]) -> Option<Vec<u8>> {
    question_visible(current)?;
    let mut kept = Vec::new();
    let mut seen = false;
    while !current.is_empty() {
        let field = crate::protobuf::read_field(current)?;
        if field.number == 7 {
            if field.wire_type != 0 || seen {
                return None;
            }
            seen = true;
        } else {
            kept.extend_from_slice(&current[..field.end]);
        }
        current = &current[field.end..];
    }
    number(&mut kept, 7, 2);
    let mut body = Vec::new();
    bytes(&mut body, 1, &kept);
    Some(body)
}

fn configure_rooms(space: &str, open: bool, names: &[String], sequence: u64) -> Option<Vec<u8>> {
    (names.len() <= 100).then_some(())?;
    let mut body = named(space);
    number(&mut body, 2, if open { 2 } else { 1 });
    for (index, name) in names.iter().enumerate() {
        allowed_text(name, 100).then_some(())?;
        let mut room = Vec::new();
        append_text(&mut room, 3, name);
        let mut row = Vec::new();
        bytes(&mut row, 1, &room);
        number(&mut row, 2, sequence.checked_add(index as u64)?);
        bytes(&mut body, 4, &row);
    }
    Some(body)
}

fn assign_room(
    space: &str,
    room: &str,
    people: &[String],
    unassigning: &[String],
    roster: &[Vec<u8>],
) -> Option<Vec<u8>> {
    let len = people.len() + unassigning.len();
    (len <= 256).then_some(())?;
    let mut seen = BTreeSet::new();
    for person in unassigning {
        let entry = find_row(roster, person)?;
        if text(entry, 4) != Ok(Some(room)) {
            return None;
        }
    }
    if people
        .iter()
        .chain(unassigning)
        .any(|person| !seen.insert(person) || find_row(roster, person).is_none())
    {
        return None;
    }
    let mut body = named(space);
    for person in unassigning {
        append_text(&mut body, 3, person);
    }
    if !people.is_empty() || unassigning.is_empty() {
        let mut update = Vec::new();
        bytes(&mut update, 1, &named(room));
        for person in people {
            append_text(&mut update, 3, person);
        }
        bytes(&mut body, 5, &update);
    }
    Some(body)
}

fn hand_raised(hand: &[u8]) -> bool {
    scalar(hand, 3).is_ok_and(|value| value != Some(0))
}

fn allowed_text(text: &str, maximum: usize) -> bool {
    !text.trim().is_empty() && text.len() <= maximum && !text.contains('\0')
}

fn in_space(name: &str, space: &str) -> bool {
    name.len() <= 512
        && !name.contains("..")
        && name
            .strip_prefix(space)
            .is_some_and(|suffix| suffix.starts_with('/') && suffix.len() > 1)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'?' | b'#'))
}

fn find_row<'a>(rows: &'a [Vec<u8>], name: &str) -> Option<&'a [u8]> {
    rows.iter()
        .find(|row| text(row, 1) == Ok(Some(name)))
        .map(Vec::as_slice)
}

fn named(name: &str) -> Vec<u8> {
    let mut value = Vec::new();
    append_text(&mut value, 1, name);
    value
}

fn create(parent: &str, value: &[u8]) -> Vec<u8> {
    let mut body = named(parent);
    bytes(&mut body, 2, value);
    body
}

fn repeated(body: &[u8], tag: u64, cap: usize) -> Result<Vec<&[u8]>, RpcError> {
    let mut rows = Vec::new();
    for (entry, payload) in checked_fields(body)? {
        if entry.number == tag {
            if entry.wire_type != 2 || rows.len() == cap {
                return Err(MALFORMED);
            }
            rows.push(payload);
        }
    }
    Ok(rows)
}
