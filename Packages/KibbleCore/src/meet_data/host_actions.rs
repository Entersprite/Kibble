use super::{admission, can_manage};

#[derive(Clone, Copy)]
#[repr(u8)]
enum Action {
    AllowCamera,
    AllowChatMessages,
    AllowJoinRequests,
    AllowJoiningBeforeHost,
    AllowMicrophone,
    AllowReactions,
    AllowScreenSharing,
    AnswerQuestion,
    AskQuestion,
    AssignRoom,
    Attendance,
    BlockParticipant,
    Captions,
    Chat,
    ChatWaitingRoom,
    ClosePoll,
    CloseRooms,
    CreateAndOpenRooms,
    CreatePoll,
    CreateRooms,
    EndConference,
    HostManagement,
    KeepHandRaised,
    LowerAllHands,
    LowerParticipantHand,
    MuteAllParticipants,
    MuteParticipant,
    Notes,
    OpenRooms,
    React,
    Recording,
    Refresh,
    RemoveParticipant,
    RespondToAdmission,
    RespondToAdmissions,
    SendParticipantToWaitingRoom,
    SetCohost,
    SetMeetingAccess,
    SetMeetingMessagePin,
    SetPinForEveryone,
    SharePollResults,
    Transcription,
    VotePoll,
    VoteQuestion,
}
use Action::*;

// Match the Swift client-facing alphabetical ordering.
const ACTIONS: &[(Action, &str)] = &[
    (AllowCamera, "allowCamera"),
    (AllowChatMessages, "allowChatMessages"),
    (AllowJoinRequests, "allowJoinRequests"),
    (AllowJoiningBeforeHost, "allowJoiningBeforeHost"),
    (AllowMicrophone, "allowMicrophone"),
    (AllowReactions, "allowReactions"),
    (AllowScreenSharing, "allowScreenSharing"),
    (AnswerQuestion, "answerQuestion"),
    (AskQuestion, "askQuestion"),
    (AssignRoom, "assignRoom"),
    (Attendance, "attendance"),
    (BlockParticipant, "blockParticipant"),
    (Captions, "captions"),
    (Chat, "chat"),
    (ChatWaitingRoom, "chatWaitingRoom"),
    (ClosePoll, "closePoll"),
    (CloseRooms, "closeRooms"),
    (CreateAndOpenRooms, "createAndOpenRooms"),
    (CreatePoll, "createPoll"),
    (CreateRooms, "createRooms"),
    (EndConference, "endConference"),
    (HostManagement, "hostManagement"),
    (KeepHandRaised, "keepHandRaised"),
    (LowerAllHands, "lowerAllHands"),
    (LowerParticipantHand, "lowerParticipantHand"),
    (MuteAllParticipants, "muteAllParticipants"),
    (MuteParticipant, "muteParticipant"),
    (Notes, "notes"),
    (OpenRooms, "openRooms"),
    (React, "react"),
    (Recording, "recording"),
    (Refresh, "refresh"),
    (RemoveParticipant, "removeParticipant"),
    (RespondToAdmission, "respondToAdmission"),
    (RespondToAdmissions, "respondToAdmissions"),
    (SendParticipantToWaitingRoom, "sendParticipantToWaitingRoom"),
    (SetCohost, "setCohost"),
    (SetMeetingAccess, "setMeetingAccess"),
    (SetMeetingMessagePin, "setMeetingMessagePin"),
    (SetPinForEveryone, "setPinForEveryone"),
    (SharePollResults, "sharePollResults"),
    (Transcription, "transcription"),
    (VotePoll, "votePoll"),
    (VoteQuestion, "voteQuestion"),
];

const INITIAL: &[Action] = &[
    Refresh,
    React,
    Chat,
    Captions,
    Recording,
    Transcription,
    Notes,
    Attendance,
    CreatePoll,
    VotePoll,
    ClosePoll,
    SharePollResults,
    AskQuestion,
    VoteQuestion,
    AnswerQuestion,
    CreateRooms,
    CreateAndOpenRooms,
    OpenRooms,
    CloseRooms,
    AssignRoom,
];

fn bit(action: Action) -> u64 {
    1 << action as u8
}

fn bits(actions: &[Action]) -> u64 {
    actions.iter().fold(0, |mask, &action| mask | bit(action))
}

pub fn action_mask(value: &str) -> u64 {
    ACTIONS
        .iter()
        .find(|(_, name)| *name == value)
        .map_or(0, |&(action, _)| bit(action))
}

pub fn before_snapshot(mut visit: impl FnMut(&'static str)) {
    let excluded = bits(&[
        Captions,
        SharePollResults,
        CreateRooms,
        CloseRooms,
        AssignRoom,
    ]);
    for &action in INITIAL {
        if excluded & bit(action) == 0 {
            if let Some(&(_, name)) = ACTIONS.get(action as usize) {
                visit(name);
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct ActionPolicy {
    pub role: u64,
    pub denied: u64,
    pub unavailable: u16,
    pub active_preset: u8,
    pub available_presets: u8,
    pub has_host_settings: bool,
    pub management: bool,
    pub can_remove: bool,
    pub can_pin_everyone: bool,
    pub waiting_room: bool,
    pub joining_known: bool,
    pub join_requests_known: bool,
    pub chat_known: bool,
    pub screen_known: bool,
    pub microphone_known: bool,
    pub camera_known: bool,
    pub keep_hand: bool,
    pub channels_known: bool,
    pub messages: bool,
    pub reactions: bool,
    pub captions: bool,
    pub chat_allowed: bool,
    pub waiting_chat_allowed: bool,
    pub reactions_locked: bool,
    pub polls_accepting: bool,
    pub questions_accepting: bool,
    pub rooms_open: bool,
    pub rooms_closing: bool,
}

impl ActionPolicy {
    fn missing(&self, field: u32) -> bool {
        self.unavailable & (1 << field) != 0
    }

    pub fn publishes_settings(&self) -> bool {
        self.has_host_settings && can_manage(self.role) && !self.missing(1)
    }
}

pub fn visit_actions(policy: &ActionPolicy, mut visit: impl FnMut(&'static str)) {
    let mut available = bits(INITIAL) | host_actions(policy);
    if policy.keep_hand {
        available |= bit(KeepHandRaised);
    }
    for (field, actions) in [
        (
            1,
            [React, Chat, Recording, Transcription, Notes, Attendance].as_slice(),
        ),
        (4, &[VotePoll, ClosePoll, SharePollResults]),
        (5, &[CreatePoll, VotePoll, ClosePoll, SharePollResults]),
        (6, &[VoteQuestion, AnswerQuestion]),
        (7, &[AskQuestion, VoteQuestion, AnswerQuestion]),
        (
            8,
            &[
                CreateRooms,
                CreateAndOpenRooms,
                OpenRooms,
                CloseRooms,
                AssignRoom,
            ],
        ),
        (9, &[AssignRoom]),
    ] {
        if policy.missing(field) {
            available &= !bits(actions);
        }
    }
    if !policy.chat_allowed || (policy.channels_known && !policy.messages) {
        available &= !bit(Chat);
    }
    if policy.messages && !policy.missing(3) {
        available |= bit(SetMeetingMessagePin);
    }
    if policy.waiting_chat_allowed {
        available |= bit(ChatWaitingRoom);
    }
    if policy.reactions_locked || (policy.channels_known && !policy.reactions) {
        available &= !bit(React);
    }
    for (enabled, action) in [
        (policy.captions, Captions),
        (policy.polls_accepting, CreatePoll),
        (policy.questions_accepting, AskQuestion),
    ] {
        if !enabled {
            available &= !bit(action);
        }
    }
    let unavailable_rooms = if policy.rooms_closing {
        bits(&[
            CreateRooms,
            CreateAndOpenRooms,
            OpenRooms,
            CloseRooms,
            AssignRoom,
        ])
    } else if policy.rooms_open {
        bits(&[CreateAndOpenRooms, OpenRooms])
    } else {
        bits(&[CreateRooms, CloseRooms])
    };
    available &= !(unavailable_rooms | policy.denied);
    for &(action, name) in ACTIONS {
        if available & bit(action) != 0 {
            visit(name);
        }
    }
}

fn host_actions(policy: &ActionPolicy) -> u64 {
    let organizer = policy.role == 1;
    let mut actions = 0;
    if policy.can_remove {
        actions |= bits(&[RemoveParticipant, BlockParticipant]);
        if organizer {
            actions |= bit(SendParticipantToWaitingRoom);
        }
    }
    if can_manage(policy.role) {
        actions |= bits(&[LowerParticipantHand, LowerAllHands]);
    }
    if policy.can_pin_everyone {
        actions |= bit(SetPinForEveryone);
    }
    let scope = admission(policy.role, !policy.missing(1), policy.management);
    if scope > 0 {
        actions |= bit(RespondToAdmission);
        if organizer {
            actions |= bit(RespondToAdmissions);
        }
    }
    if !policy.publishes_settings() {
        return actions;
    }
    if organizer {
        if !policy.waiting_room && policy.joining_known {
            actions |= bit(AllowJoiningBeforeHost);
        }
        if policy.active_preset != 0 && policy.available_presets & !policy.active_preset != 0 {
            actions |= bit(SetMeetingAccess);
        }
        if policy.join_requests_known {
            actions |= bit(AllowJoinRequests);
        }
    }
    if policy.management || organizer {
        actions |= bits(&[HostManagement, MuteParticipant]);
    }
    if policy.management {
        actions |= bits(&[AllowReactions, EndConference]);
        if organizer {
            actions |= bits(&[SetCohost, MuteAllParticipants]);
        }
        for (known, action) in [
            (policy.chat_known, AllowChatMessages),
            (policy.screen_known, AllowScreenSharing),
            (policy.microphone_known, AllowMicrophone),
            (policy.camera_known, AllowCamera),
        ] {
            if known {
                actions |= bit(action);
            }
        }
    }
    actions
}
