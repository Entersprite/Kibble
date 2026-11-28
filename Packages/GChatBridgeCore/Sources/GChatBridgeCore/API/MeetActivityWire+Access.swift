import Foundation

public extension MeetActivityWire {
    enum AccessPreset: String, CaseIterable, Encodable, Sendable {
        case open, trusted, restricted

        var wireValue: UInt64 {
            switch self {
            case .open: 1
            case .trusted: 2
            case .restricted: 3
            }
        }

        var policyMask: UInt8 {
            1 << (wireValue - 1)
        }

        init?(wireValue: UInt64) {
            guard let preset = Self.allCases.first(where: { $0.wireValue == wireValue }) else { return nil }
            self = preset
        }
    }

    static func meetingAccessPreset(in space: Data, saved: Bool = false) -> AccessPreset? {
        let facts = MeetHostPolicy.observe(space)
        return saved ? facts.savedPreset : facts.preset
    }

    static func joinRequestsAllowed(in space: Data, saved: Bool = false) -> Bool? {
        let facts = MeetHostPolicy.observe(space)
        return saved ? facts.savedJoinRequests : facts.joinRequests
    }

    static func availableMeetingAccessPresets(in space: Data) -> [AccessPreset] {
        MeetHostPolicy.observe(space).availablePresets
    }

    static func meetingAccessPreset(
        _ preset: AccessPreset,
        space: String,
        requestID: UUID
    ) throws -> Request {
        try Request(
            activity: .meetingAccess(preset: preset, requestID: requestID),
            body: MeetHostPolicy.write(space: space, request: requestID, preset: preset)
        )
    }
}
