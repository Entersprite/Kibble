import Foundation

/// Private hosted activity intent. The service uses its own provider observations.
enum MeetActivityCommand: Encodable, Sendable {
    case artifact(kind: String, start: Bool, session: String?, requestID: UUID, captionLanguage: String?)
    case attendance(enabled: Bool, requestID: UUID)
    case hostSetting(setting: MeetActivityWire.HostSetting, enabled: Bool, requestID: UUID)
    case meetingAccess(preset: MeetActivityWire.AccessPreset, requestID: UUID)
    case createPoll(parent: String, title: String, options: [String], sequence: UInt64)
    case updatePoll(name: String, open: Bool?, resultsVisible: Bool?)
    case votePoll(name: String, option: String)
    case createQuestion(parent: String, text: String, anonymous: Bool, sequence: UInt64)
    case voteQuestion(name: String, voted: Bool)
    case answerQuestion(name: String)
    case initializeRooms
    case configureRooms(open: Bool, names: [String], sequence: UInt64)
    case assignRoom(room: String, people: [String], unassigning: [String])
    case raiseHand
    case lowerHand(name: String)
    case clearHands

    var method: String {
        switch self {
        case .artifact, .attendance, .hostSetting, .meetingAccess:
            "MeetingSpaceService/UpdateMeetingSpace"
        case .createPoll: "MeetingPollService/CreatePoll"
        case .updatePoll: "MeetingPollService/UpdatePoll"
        case .votePoll: "MeetingPollService/SubmitPollAnswer"
        case .createQuestion: "MeetingQuestionService/CreateQuestion"
        case .voteQuestion: "MeetingQuestionService/CastQuestionVote"
        case .answerQuestion: "MeetingQuestionService/UpdateQuestion"
        case .initializeRooms: "MeetingBreakoutStateService/InitializeBreakoutState"
        case .configureRooms, .assignRoom: "MeetingBreakoutStateService/ConfigureBreakoutSessions"
        case .raiseHand: "MeetingHandRaiseService/CreateHandRaise"
        case .lowerHand: "MeetingHandRaiseService/DeleteHandRaise"
        case .clearHands: "MeetingHandRaiseService/ClearHandRaises"
        }
    }
}
