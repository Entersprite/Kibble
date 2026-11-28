import Foundation

/// Standalone platform DTOs used by the original and candidate confirmation methods.
enum MeetCallWire {
    enum WireError: Error { case malformedResponse, invalidIdentifier }
}

public enum MeetDeviceWire {
    public enum Role: Sendable { case host, cohost }
}

public enum MeetCallCollectionsWire {
    public struct Devices: Sendable {}

    static func version(_ full: Data) throws -> UInt64 {
        let metadata = try MeetProto.payload(1, full)
        let version = try MeetActivityCollections.has(1, metadata) ? MeetProto.value(1, metadata) : 0
        guard version <= UInt64(Int64.max) else { throw MeetCallWire.WireError.malformedResponse }
        return version
    }
}

enum MeetActivityWire {
    static func validBreakoutRoom(_ name: String, in space: String) -> Bool {
        if name.utf8.count == 36, UUID(uuidString: name) != nil {
            return true
        }
        return name.hasPrefix(space + "/") && name.hasPrefix("spaces/") && name.utf8.count <= 512
            && !name.contains("..") && !name.contains("?") && !name.contains("#")
            && name.utf8.allSatisfy { (33 ... 126).contains($0) }
    }
}

enum ChatError: Error {
    case transport(String)
}

struct CallActivity: Decodable {
    let action: String
    let enabled: Bool
    let text: String
    let options: [String]
    let selections: [Int]
    let resourceID: UUID?
    let recordingCaptionLanguage: String?
    let participantIDs: [UUID]
}

struct ActivityState: Decodable {
    struct Artifact: Decodable {
        let kind: String
        let phase: String
        let recordingCaptionLanguage: String?
    }

    struct Poll: Decodable {
        let id: UUID
        let question: String
        let options: [String]
        let resultsVisible: Bool?
        let isOpen: Bool
        let selections: [Int]
    }

    struct Question: Decodable {
        let id: UUID
        let text: String
        let isAnswered: Bool
        let hasVoted: Bool
    }

    struct Room: Decodable {
        let id: UUID
        let name: String
        let isOpen: Bool
        let participants: [UUID]
    }

    let artifacts: [Artifact]
    let attendanceReportEnabled: Bool?
    let polls: [Poll]
    let questions: [Question]
    let rooms: [Room]
}

struct NativeMeetCallSession {
    let activities: ActivityState
}

struct ConfirmationFixture: Decodable {
    let activity: CallActivity
    let state: ActivityState
    let baseline: Set<UUID>
}
