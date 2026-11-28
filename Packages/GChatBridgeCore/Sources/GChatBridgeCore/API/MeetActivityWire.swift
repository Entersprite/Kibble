import Foundation

/// Current Meet activity wire. Builders do not send requests. Resource names
/// must come from the same joined meeting's confirmed collection.
public enum MeetActivityWire {
    public struct Request: Sendable {
        let activity: MeetActivityCommand
        public var method: String {
            activity.method
        }

        public let body: Data
        func validateScope(_ space: String, observed: MeetActivityCollections.Snapshot? = nil) throws {
            let name: String = if [
                "MeetingSpaceService/UpdateMeetingSpace",
                "MeetingPollService/UpdatePoll",
                "MeetingQuestionService/UpdateQuestion"
            ].contains(method) {
                try MeetProto.text(1, MeetProto.payload(1, body))
            } else {
                try MeetProto.text(1, body)
            }
            if name == space || name.hasPrefix(space + "/") {
                return
            }
            let field: Int? = switch method {
            case "MeetingPollService/UpdatePoll", "MeetingPollService/SubmitPollAnswer": 4
            case "MeetingPollService/CreatePoll": 5
            case "MeetingQuestionService/UpdateQuestion", "MeetingQuestionService/CastQuestionVote": 6
            case "MeetingQuestionService/CreateQuestion": 7
            default: nil
            }
            guard let field, observed?.containsGlobalResource(name, field: field, space: space) == true else {
                throw MeetCallWire.WireError.invalidIdentifier
            }
        }
    }

    public static func artifact(
        space: String,
        kind: String,
        start: Bool,
        session: String?,
        requestID: UUID,
        recordingCaptionLanguage: String? = nil
    ) throws -> Request {
        let fields: [String: (UInt64, String)] = [
            "recording": (20, "recording_session_info"),
            "transcription": (17, "transcription_session_info"),
            "notes": (29, "smart_notes_session_info")
        ]
        guard let (field, path) = fields[kind] else { throw MeetCallWire.WireError.invalidIdentifier }
        var state = MeetProto.number(1, start ? 1 : 3)
        if let recordingCaptionLanguage {
            guard kind == "recording", start, MeetCaptionWire.validLanguage(recordingCaptionLanguage)
            else { throw MeetCallWire.WireError.invalidIdentifier }
            state += MeetProto.bytes(6, MeetProto.string(1, recordingCaptionLanguage))
        }
        var info = MeetProto.bytes(2, state)
        if recordingCaptionLanguage != nil {
            info += MeetProto.number(4, 1)
        }
        if !start {
            guard let session, !session.isEmpty, session.utf8.count <= 512 else {
                throw MeetCallWire.WireError.invalidIdentifier
            }
            info = MeetProto.string(1, session) + info
        }
        let mask = "call_info." + path + (start ? "" : ".session_state_info.session_state")
        return try updateSpace(
            space,
            callInfo: MeetProto.bytes(field, info),
            mask: [mask],
            requestID: requestID,
            activity: .artifact(
                kind: kind, start: start, session: start ? nil : session, requestID: requestID,
                captionLanguage: recordingCaptionLanguage
            )
        )
    }

    public static func recordingCaptionLanguage(in session: Data) -> String? {
        MeetActivityObservations.recordingLanguage(session)
    }

    public static func attendance(space: String, enabled: Bool, requestID: UUID) throws -> Request {
        try updateSpace(
            space,
            callInfo: MeetProto.bytes(11, MeetProto.number(4, enabled ? 1 : 0)),
            mask: ["call_info.settings.attendance_report_enabled"],
            requestID: requestID,
            activity: .attendance(enabled: enabled, requestID: requestID)
        )
    }

    static func endConferenceBody(space: String) throws -> Data {
        guard MeetDeviceWire.validSpace(space) else { throw MeetCallWire.WireError.invalidIdentifier }
        return MeetProto.string(1, space)
    }

    static func updateSpace(
        _ space: String,
        callInfo: Data,
        mask: [String],
        requestID: UUID,
        savedSettings: Data? = nil,
        activity: MeetActivityCommand
    ) throws -> Request {
        guard MeetDeviceWire.validSpace(space) else { throw MeetCallWire.WireError.invalidIdentifier }
        var resource = MeetProto.string(1, space) + MeetProto.bytes(6, callInfo)
        if let savedSettings {
            resource += MeetProto.bytes(15, savedSettings)
        }
        let paths = mask.reduce(into: Data()) { $0 += MeetProto.string(1, $1) }
        return Request(
            activity: activity,
            body: MeetProto.bytes(1, resource) + MeetProto.bytes(2, paths)
                + MeetProto.string(3, requestID.uuidString)
        )
    }

    public static func createPoll(
        parent: String,
        title: String,
        options: [String],
        sequence: UInt64
    ) throws -> Request {
        try validateText(title, maximum: 1000)
        guard options.count >= 2, options.count <= 10 else { throw MeetCallWire.WireError.invalidIdentifier }
        var question = MeetProto.string(1, title)
        for option in options {
            try validateText(option, maximum: 1000); question += MeetProto.bytes(
                2,
                MeetProto.string(1, option)
            )
        }
        let poll = MeetProto.number(2, sequence) + MeetProto.number(3, 2)
            + MeetProto.number(5, 2) + MeetProto.number(6, 1) + MeetProto.number(7, 1)
            + MeetProto.bytes(4, MeetProto.bytes(1, question))
        return try create(
            .createPoll(parent: parent, title: title, options: options, sequence: sequence),
            parent: parent, value: poll, field: 5
        )
    }

    /// Native Meet sends the complete editable poll, without a field mask.
    /// Copy current title/options/state/privacy; never reconstruct it from UI text.
    public static func updatePoll(
        _ current: Data, open: Bool? = nil, resultsVisible: Bool? = nil
    ) throws -> Request {
        let name = try MeetProto.text(1, current)
        try activityResource(name, field: 4)
        let state = try MeetProto.value(3, current)
        let visibility = try MeetProto.value(5, current)
        let anonymity = try MeetProto.value(6, current)
        guard (1 ... 3).contains(state), (1 ... 2).contains(visibility), (1 ... 2).contains(anonymity)
        else { throw MeetCallWire.WireError.malformedResponse }
        var poll = MeetProto.string(1, name)
            + MeetProto.number(3, open.map { $0 ? 2 : 3 } ?? state)
            + MeetProto.number(5, resultsVisible.map { $0 ? 1 : 2 } ?? visibility)
            + MeetProto.number(6, anonymity)
        if MeetActivityCollections.has(7, current) {
            let option = try MeetProto.value(7, current)
            guard option <= 1 else { throw MeetCallWire.WireError.malformedResponse }
            poll += MeetProto.number(7, option)
        }
        for question in ProtoFieldScan.payloads(ofField: 4, in: current) {
            poll += MeetProto.bytes(4, question)
        }
        return Request(
            activity: .updatePoll(name: name, open: open, resultsVisible: resultsVisible),
            body: MeetProto.bytes(1, poll)
        )
    }

    public static func votePoll(_ name: String, option: String) throws -> Request {
        try activityResource(name, field: 4)
        try validateText(option, maximum: 1000)
        return Request(
            activity: .votePoll(name: name, option: option),
            body:
            MeetProto.string(1, name) + MeetProto.bytes(2, MeetProto.string(1, option))
        )
    }

    public static func createQuestion(
        parent: String,
        text: String,
        anonymous: Bool,
        sequence: UInt64
    ) throws -> Request {
        try validateText(text, maximum: 4000)
        return try create(
            .createQuestion(parent: parent, text: text, anonymous: anonymous, sequence: sequence),
            parent: parent,
            value:
            MeetProto.number(2, sequence) + MeetProto.string(4, text) + MeetProto.number(6, 1) + MeetProto
                .number(
                    7,
                    1
                )
                + MeetProto.number(11, anonymous ? 1 : 0),
            field: 7
        )
    }

    public static func voteQuestion(_ name: String, voted: Bool) throws -> Request {
        try activityResource(name, field: 6)
        return Request(
            activity: .voteQuestion(name: name, voted: voted),
            body:
            MeetProto.string(1, name) + MeetProto.number(2, voted ? 1 : 2)
        )
    }

    public static func answerQuestion(_ current: Data) throws -> Request {
        let name = try MeetProto.text(1, current)
        try activityResource(name, field: 6)
        guard let preserved = ProtoFieldScan.removingVarint(7, from: current) else {
            throw MeetCallWire.WireError.malformedResponse
        }
        // Native Meet clones the current question and changes AnswerState (7),
        // leaving visibility State (6) and unknown fields intact, without a mask.
        return Request(
            activity: .answerQuestion(name: name),
            body: MeetProto.bytes(1, preserved + MeetProto.number(7, 2))
        )
    }

    private static func create(
        _ activity: MeetActivityCommand, parent: String, value: Data, field: Int
    ) throws -> Request {
        try activityResource(parent, field: field)
        return Request(activity: activity, body: MeetProto.string(1, parent) + MeetProto.bytes(2, value))
    }

    private static func activityResource(_ name: String, field: Int) throws {
        if MeetActivityCollections.isGlobalResource(name, field: field) {
            return
        }
        try resource(name)
    }

    static func resource(_ name: String) throws {
        guard name.hasPrefix("spaces/"), name.utf8.count <= 512,
              !name.contains(".."), !name.contains("?"), !name.contains("#"),
              name.utf8.allSatisfy({ (33 ... 126).contains($0) })
        else { throw MeetCallWire.WireError.invalidIdentifier }
    }

    static func validateText(_ text: String, maximum: Int) throws {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              text.utf8.count <= maximum,
              !text.contains("\0") else { throw MeetCallWire.WireError.invalidIdentifier }
    }
}

public extension MeetActivityWire {
    static func continuousChatGroup(in space: Data) -> String? {
        MeetHostPolicy.observe(space).continuousChat
    }

    static func waitingRoomEnabled(in space: Data) -> Bool? {
        MeetHostPolicy.observe(space).waitingRoom
    }

    static func joiningBeforeHostAllowed(in space: Data, saved: Bool = false) -> Bool? {
        let facts = MeetHostPolicy.observe(space)
        return saved ? facts.savedJoiningBeforeHost : facts.joiningBeforeHost
    }

    static func hostSettings(in space: Data) -> (managementEnabled: Bool, reactionsAllowed: Bool)? {
        let facts = MeetHostPolicy.observe(space)
        guard let management = facts.management, let locked = facts.reactionsLocked else { return nil }
        return (management, !locked)
    }

    static func chatSendingPolicy(
        in space: Data, saved: Bool = false, includingDefault: Bool = false
    ) -> Bool? {
        let facts = MeetHostPolicy.observe(space)
        if saved {
            return includingDefault ? facts.savedChatWithDefault : facts.savedChat
        }
        return includingDefault ? facts.chatWithDefault : facts.chat
    }

    static func screenSharingPolicy(in space: Data, saved: Bool = false) -> Bool? {
        let facts = MeetHostPolicy.observe(space)
        return saved ? facts.savedScreen : facts.screen
    }

    static func microphonePolicy(in space: Data) -> Bool? {
        MeetHostPolicy.observe(space).microphone
    }

    static func cameraPolicy(in space: Data) -> Bool? {
        MeetHostPolicy.observe(space).camera
    }
}
