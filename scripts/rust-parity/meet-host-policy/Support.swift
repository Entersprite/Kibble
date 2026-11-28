import Foundation

enum MeetCallWire {
    enum WireError: Error { case malformedResponse, invalidIdentifier }
}

public enum MeetDeviceWire {
    public enum Role: UInt64, Sendable {
        case host = 1, participant = 3, cohost = 5
    }

    static func validSpace(_ value: String) -> Bool {
        let identifier = value.dropFirst(7).utf8
        return value.hasPrefix("spaces/") && (1 ... 128).contains(identifier.count) && identifier.allSatisfy {
            (48 ... 57).contains($0) || (65 ... 90).contains($0) || (97 ... 122)
                .contains($0) || $0 == 45 || $0 == 95
        }
    }
}

enum MeetCaptionWire {
    static func validLanguage(_ value: String) -> Bool {
        !value.isEmpty
    }
}

public enum MeetActivityCollections {
    public struct HostAccess {
        let version: UInt64
        let role: MeetDeviceWire.Role?
    }

    struct Snapshot {
        func containsGlobalResource(_: String, field _: Int, space _: String) -> Bool {
            false
        }
    }

    static func has(_ field: Int, _ data: Data) -> Bool {
        ProtoFieldScan.fields(in: data).fields.contains { $0.number == field }
    }

    static func isGlobalResource(_: String, field _: Int) -> Bool {
        false
    }
}

enum MeetActivityObservations {
    static func recordingLanguage(_: Data) -> String? {
        nil
    }
}

struct Facts: Decodable {
    let role: UInt64
    let preset: String?
    let presets: [String]
    let unavailable: Set<Int>
    let denied: Set<String>
    let flags: Set<String>

    func enabled(_ field: String) -> Bool {
        flags.contains(field)
    }
}

let initial = [
    "refresh", "react", "chat", "captions", "recording", "transcription", "notes", "attendance",
    "createPoll", "votePoll", "closePoll", "sharePollResults", "askQuestion", "voteQuestion",
    "answerQuestion",
    "createRooms", "createAndOpenRooms", "openRooms", "closeRooms", "assignRoom"
]

#if KIBBLE_HOST_REFERENCE
    func initialActions() -> [String] {
        initial
            .filter {
                !["captions", "sharePollResults", "createRooms", "closeRooms", "assignRoom"].contains($0)
            }
    }

    func currentActions(_ facts: Facts) -> (names: [String], publishesSettings: Bool) {
        let organizer = facts.role == 1
        let manages = organizer || facts.role == 5
        let publishes = manages && facts.enabled("settings") && !facts.unavailable.contains(1)
        var actions = Set(initial)
        if facts.enabled("remove") {
            actions.formUnion(["removeParticipant", "blockParticipant"])
            if organizer {
                actions.insert("sendParticipantToWaitingRoom")
            }
        }
        if manages {
            actions.formUnion(["lowerParticipantHand", "lowerAllHands"])
        }
        if facts.enabled("pin") {
            actions.insert("setPinForEveryone")
        }
        if organizer {
            actions.formUnion(["respondToAdmission", "respondToAdmissions"])
        } else if facts.role == 5, facts.enabled("managed"), !facts.unavailable.contains(1) {
            actions.insert("respondToAdmission")
        }
        if publishes {
            if organizer, !facts.enabled("waiting"), facts.enabled("joiningKnown") {
                actions.insert("allowJoiningBeforeHost")
            }
            if organizer, let preset = facts.preset, facts.presets.contains(where: { $0 != preset }) {
                actions.insert("setMeetingAccess")
            }
            if organizer, facts.enabled("requestsKnown") {
                actions.insert("allowJoinRequests")
            }
            if organizer || facts
                .enabled("managed") {
                actions.formUnion(["hostManagement", "muteParticipant"])
            }
            if facts.enabled("managed") {
                actions.formUnion(["allowReactions", "endConference"])
                if organizer {
                    actions.formUnion(["setCohost", "muteAllParticipants"])
                }
                for action in ["allowChatMessages", "allowScreenSharing", "allowMicrophone", "allowCamera"]
                    where facts.enabled(action) {
                    actions.insert(action)
                }
            }
        }
        return (activityActions(actions, facts: facts), publishes)
    }

    func activityActions(_ available: Set<String>, facts: Facts) -> [String] {
        var actions = available
        if facts.enabled("keepHand") {
            actions.insert("keepHandRaised")
        }
        let dependencies: [Int: Set<String>] = [
            1: ["react", "chat", "recording", "transcription", "notes", "attendance"],
            4: ["votePoll", "closePoll", "sharePollResults"],
            5: ["createPoll", "votePoll", "closePoll", "sharePollResults"],
            6: ["voteQuestion", "answerQuestion"],
            7: ["askQuestion", "voteQuestion", "answerQuestion"],
            8: ["createRooms", "createAndOpenRooms", "openRooms", "closeRooms", "assignRoom"],
            9: ["assignRoom"]
        ]
        for field in facts.unavailable {
            actions.subtract(dependencies[field] ?? [])
        }
        if !facts.enabled("chat") || (facts.enabled("channels") && !facts.enabled("messages")) {
            actions.remove("chat")
        }
        if facts.enabled("messages"),
           !facts.unavailable.contains(3) {
            actions.insert("setMeetingMessagePin")
        }
        if facts.enabled("waitingChat") {
            actions.insert("chatWaitingRoom")
        }
        if facts.enabled("locked") || (facts.enabled("channels") && !facts.enabled("reactions")) {
            actions.remove("react")
        }
        if !facts.enabled("captions") {
            actions.remove("captions")
        }
        if !facts.enabled("polls") {
            actions.remove("createPoll")
        }
        if !facts.enabled("questions") {
            actions.remove("askQuestion")
        }
        if facts.enabled("closing") {
            actions.subtract(["createRooms", "createAndOpenRooms", "openRooms", "closeRooms", "assignRoom"])
        } else if facts.enabled("open") {
            actions.subtract(["createAndOpenRooms", "openRooms"])
        } else {
            actions.subtract(["createRooms", "closeRooms"])
        }
        actions.subtract(facts.denied)
        return actions.sorted()
    }

    func permissionFacts(
        role: UInt64,
        chat: Bool?,
        legacy: Bool,
        microphone: Bool?,
        camera: Bool?,
        screen: Bool?
    ) -> [Bool] {
        let manager = role == 1 || role == 5
        return [
            chat == false ? manager : !legacy,
            manager || microphone != false,
            manager || camera != false,
            manager || screen != false
        ]
    }

    func roleAccepted(_ last: UInt64?, prior: UInt64, revision: UInt64, role: UInt64) -> Bool {
        last
            .map {
                revision > $0 || (revision == $0 && ((role != 1 && role != 5) || (prior == 1 && role == 5)))
            } ??
            true
    }

    func grantAccepted(_ last: UInt64?, revision: UInt64, enabled: Bool) -> Bool {
        last.map { revision > $0 || (revision == $0 && !enabled) } ?? true
    }
#else
    func initialActions() -> [String] {
        MeetHostPolicy.beforeSnapshot()
    }

    func currentActions(_ facts: Facts) -> (names: [String], publishesSettings: Bool) {
        var input = MeetHostPolicy.ActionInput()
        input.role = MeetDeviceWire.Role(rawValue: facts.role)
        input.denied = facts.denied
        input.unavailable = facts.unavailable
        input.activePreset = facts.preset.flatMap(MeetActivityWire.AccessPreset.init(rawValue:))
        input.availablePresets = facts.presets.compactMap(MeetActivityWire.AccessPreset.init(rawValue:))
        input.hasHostSettings = facts.enabled("settings")
        input.management = facts.enabled("managed")
        input.canRemove = facts.enabled("remove")
        input.canPinEveryone = facts.enabled("pin")
        input.waitingRoom = facts.enabled("waiting")
        input.joiningKnown = facts.enabled("joiningKnown")
        input.joinRequestsKnown = facts.enabled("requestsKnown")
        input.chatKnown = facts.enabled("allowChatMessages")
        input.screenKnown = facts.enabled("allowScreenSharing")
        input.microphoneKnown = facts.enabled("allowMicrophone")
        input.cameraKnown = facts.enabled("allowCamera")
        input.keepHand = facts.enabled("keepHand")
        input.channelsKnown = facts.enabled("channels")
        input.messages = facts.enabled("messages")
        input.reactions = facts.enabled("reactions")
        input.captions = facts.enabled("captions")
        input.chatAllowed = facts.enabled("chat")
        input.waitingChatAllowed = facts.enabled("waitingChat")
        input.reactionsLocked = facts.enabled("locked")
        input.pollsAccepting = facts.enabled("polls")
        input.questionsAccepting = facts.enabled("questions")
        input.roomsOpen = facts.enabled("open")
        input.roomsClosing = facts.enabled("closing")
        return MeetHostPolicy.actions(input)
    }

    func permissionFacts(
        role: UInt64,
        chat: Bool?,
        legacy: Bool,
        microphone: Bool?,
        camera: Bool?,
        screen: Bool?
    ) -> [Bool] {
        let value = MeetHostPolicy.permissions(
            role: MeetDeviceWire.Role(rawValue: role),
            restrictions: .init(
                chat: chat,
                legacyLock: legacy,
                microphone: microphone,
                camera: camera,
                screen: screen
            )
        )
        return [value.chat, value.microphone, value.camera, value.screen]
    }

    func roleAccepted(_ last: UInt64?, prior: UInt64, revision: UInt64, role: UInt64) -> Bool {
        MeetHostPolicy.acceptsRole(
            previous: last.map { MeetActivityCollections.HostAccess(
                version: $0,
                role: MeetDeviceWire.Role(rawValue: prior)
            ) },
            observed: .init(version: revision, role: MeetDeviceWire.Role(rawValue: role))
        )
    }

    func grantAccepted(_ last: UInt64?, revision: UInt64, enabled: Bool) -> Bool {
        MeetHostPolicy.acceptsGrant(previous: last, version: revision, enabled: enabled)
    }
#endif
