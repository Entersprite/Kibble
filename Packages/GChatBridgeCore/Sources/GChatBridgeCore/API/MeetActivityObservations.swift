import Foundation
internal import KibbleCoreFFI

/// Provider activity facts before native handles and display labels are assigned.
public enum MeetActivityObservations {
    public struct Series {
        public let name: String?
        public let accepting: Bool
        public let anonymous: Bool
    }

    public static func series(_ data: Data) -> Series {
        MeetDataBridge.read(data) { input in
            let row = kibble_meet_activity_series(input)
            return Series(
                name: MeetDataBridge.text(row.name),
                accepting: row.accepting,
                anonymous: row.anonymous
            )
        }
    }

    public struct Artifact {
        public let kind: String
        public let session: String?
        public let phase: String
        public let issue: String?
        public let language: String?
    }

    public struct Space {
        public let artifacts: [Artifact]
        public let attendance: Bool?
        public let chatLocked: Bool?
    }

    public static func space(_ data: Data) -> Space {
        var artifacts: [Artifact] = []
        let settings = withUnsafeMutablePointer(to: &artifacts) { output in
            MeetDataBridge.read(data) { kibble_meet_activity_space($0, output, collectArtifact) }
        }
        return Space(
            artifacts: artifacts, attendance: settings.present ? settings.attendance : nil,
            chatLocked: settings.present ? settings.chat_locked : nil
        )
    }

    private static let collectArtifact: KibbleMeetVisitActivityArtifact = { output, value in
        guard let output, let row = value?.pointee else { return }
        let kinds = [1: "recording", 2: "transcription", 3: "notes"]
        let phases = [1: "starting", 2: "active", 3: "stopped", 4: "preconfigured"]
        let issues = [1: "participantCompatibility", 2: "initializationFailed"]
        guard let kind = kinds[Int(row.kind)] else { return }
        output.assumingMemoryBound(to: [Artifact].self).pointee.append(Artifact(
            kind: kind, session: MeetDataBridge.text(row.session),
            phase: phases[Int(row.phase)] ?? "unknown", issue: issues[Int(row.issue)],
            language: MeetDataBridge.text(row.language)
        ))
    }

    static func recordingLanguage(_ data: Data) -> String? {
        MeetDataBridge.read(data) { MeetDataBridge.text(kibble_meet_activity_recording_language($0)) }
    }

    public struct Poll {
        public let name: String
        public let question: String
        public let options: [PollOption]
        public let open: Bool
        public let visible: Bool?
    }

    public struct PollOption {
        public let label: String
        public let votes: Int
        public let selected: Bool
    }

    public static func poll(_ data: Data, parent: String?) -> Poll? {
        guard let parent else { return nil }
        var options: [PollOption] = []
        return withUnsafeMutablePointer(to: &options) { output in
            MeetDataBridge.read(data) { input in
                MeetDataBridge.read(Data(parent.utf8)) { parent in
                    let poll = kibble_meet_activity_poll(input, parent, output, collectOption)
                    guard let name = MeetDataBridge.text(poll.name),
                          let question = MeetDataBridge.text(poll.question) else { return nil }
                    return Poll(
                        name: name, question: question, options: output.pointee, open: poll.open,
                        visible: MeetDataBridge.value(poll.visible).map { $0 == 1 }
                    )
                }
            }
        }
    }

    private static let collectOption: KibbleMeetVisitPollOption = { output, label, votes, selected in
        guard let output, let label = MeetDataBridge.text(label) else { return }
        output.assumingMemoryBound(to: [PollOption].self).pointee.append(PollOption(
            label: label, votes: Int(clamping: votes), selected: selected
        ))
    }

    public struct Question {
        public let name: String
        public let text: String
        public let votes: Int
        public let voted: Bool
        public let answered: Bool
    }

    public static func question(_ data: Data, parent: String?) -> Question? {
        guard let parent else { return nil }
        return MeetDataBridge.read(data) { input in
            MeetDataBridge.read(Data(parent.utf8)) { parent in
                let row = kibble_meet_activity_question(input, parent)
                guard let name = MeetDataBridge.text(row.name),
                      let text = MeetDataBridge.text(row.text) else { return nil }
                return Question(
                    name: name, text: text, votes: Int(clamping: row.votes), voted: row.voted,
                    answered: row.answered
                )
            }
        }
    }

    public struct Person {
        public let name: String
        public let title: String?
        public let assignedRoom: String?
    }

    public static func person(_ data: Data) -> Person? {
        MeetDataBridge.read(data) { input in
            let row = kibble_meet_activity_person(input)
            guard let name = MeetDataBridge.text(row.name) else { return nil }
            return Person(
                name: name, title: MeetDataBridge.text(row.title),
                assignedRoom: MeetDataBridge.text(row.assigned_room)
            )
        }
    }

    public struct Room {
        public let name: String
        public let title: String
        public let code: String?
        public let open: Bool
    }

    public static func rooms(_ data: Data) -> (status: UInt64, rooms: [Room]) {
        var rooms: [Room] = []
        let status = withUnsafeMutablePointer(to: &rooms) { output in
            MeetDataBridge.read(data) { kibble_meet_activity_rooms($0, output, collectRoom) }
        }
        return (status, rooms)
    }

    private static let collectRoom: KibbleMeetVisitActivityRoom = { output, value in
        guard let output, let row = value?.pointee, let name = MeetDataBridge.text(row.name),
              let title = MeetDataBridge.text(row.title) else { return }
        output.assumingMemoryBound(to: [Room].self).pointee.append(Room(
            name: name, title: title, code: MeetDataBridge.text(row.code), open: row.open
        ))
    }

    public struct Message {
        public let name: String
        public let text: String
        public let device: String?
        public let sentAt: Date?
        public let pinned: Bool?
    }

    public static func publicMessage(_ data: Data) -> Message? {
        MeetDataBridge.read(data) { input in
            let row = kibble_meet_activity_public_message(input)
            guard let name = MeetDataBridge.text(row.name),
                  let text = MeetDataBridge.text(row.text) else { return nil }
            let time = MeetDataBridge.value(row.seconds).map {
                Date(timeIntervalSince1970: Double($0) + Double(row.nanos) / 1_000_000_000)
            }
            return Message(
                name: name, text: text, device: MeetDataBridge.text(row.device), sentAt: time,
                pinned: MeetDataBridge.value(row.pinned).map { $0 == 1 }
            )
        }
    }

    public static func acceptsVersion(_ observed: UInt64, after current: UInt64?) -> Bool {
        kibble_meet_activity_accepts_version(current ?? 0, observed)
    }
}

public extension MeetActivityObservations {
    enum Confirmation: UInt8 {
        case artifact = 1
        case attendance
        case createPoll
        case askQuestion
        case sharePollResults
        case closePoll
        case votePoll
        case answerQuestion
        case voteQuestion
        case createRooms
        case openRooms
        case assignRoom
    }

    struct Observation {
        let text: String?
        let state: UInt64?
        let values: [String]
        let addressed: Bool
        let existed: Bool

        public init(
            text: String? = nil, state: UInt64? = nil, values: [String] = [],
            addressed: Bool = false, existed: Bool = false
        ) {
            self.text = text
            self.state = state
            self.values = values
            self.addressed = addressed
            self.existed = existed
        }

        public init(
            text: String? = nil, flag: Bool?, addressed: Bool = false, existed: Bool = false
        ) {
            self.init(text: text, state: flag.map { $0 ? 1 : 0 }, addressed: addressed, existed: existed)
        }

        /// Give Rust the same canonical text equality as the Swift public model.
        var bytes: Data {
            var result = text.map { MeetProto.string(1, $0.precomposedStringWithCanonicalMapping) } ?? Data()
            if let state {
                result += MeetProto.number(2, state)
            }
            for value in values {
                result += MeetProto.string(4, value.precomposedStringWithCanonicalMapping)
            }
            if addressed {
                result += MeetProto.number(5, 1)
            }
            if existed {
                result += MeetProto.number(6, 1)
            }
            return result
        }
    }

    static func confirms(
        _ rule: Confirmation, enabled: Bool, text: String? = nil, values: [String] = [],
        observations: [Observation]
    ) -> Bool {
        let expectation = Observation(text: text, state: enabled ? 1 : 0, values: values).bytes
        let report = observations.reduce(into: Data()) { $0 += MeetProto.bytes(1, $1.bytes) }
        return MeetDataBridge.read(expectation) { expected in
            MeetDataBridge.read(report) { reported in
                kibble_meet_activity_confirm(rule.rawValue, expected, reported)
            }
        }
    }
}
