import Foundation
internal import KibbleCoreFFI

public enum MeetActivityCollections {
    public struct HostAccess: Sendable {
        public let version: UInt64
        public let role: MeetDeviceWire.Role?
        public let canRemoveParticipants: Bool
        public let canUseContinuousChat: Bool
        public let canPinForEveryone: Bool
        public let canMessageWaitingRoom: Bool

        public var canManage: Bool {
            role == .host || role == .cohost
        }
    }

    public struct Snapshot: Sendable {
        public var space: Data?
        public var hostAccess: HostAccess?
        public var devices: MeetCallCollectionsWire.Devices?
        public var messages: [Data]?
        public var polls: [Data]?
        public var questions: [Data]?
        public var breakout: Data?
        public var users: [Data]?
        public var pollSeries: [Data]?
        public var questionSeries: [Data]?
        public var versions: [Int: UInt64] = [:]
        public var unavailableFields: Set<Int> = []
        fileprivate var resourceSpace: String?
        fileprivate var globalResources: [Int: Set<String>] = [:]

        init() {}

        func containsGlobalResource(_ name: String, field: Int, space: String) -> Bool {
            resourceSpace == space && globalResources[field]?.contains(name) == true
        }
    }

    public static func sync(space: String) -> Data {
        var result = Data()
        withUnsafeMutablePointer(to: &result) { output in
            MeetDataBridge.read(Data(space.utf8)) {
                kibble_meet_activity_sync($0, output, MeetDataBridge.append)
            }
        }
        return result
    }

    public static func decode(_ body: Data, space: String) throws -> Snapshot {
        try snapshot(body, space: space, isolatingFailures: false)
    }

    /// Optional activity failures must not discard the device/invitation state
    /// that drives ringing, peer joins, cleanup and termination.
    static func availableSnapshot(_ body: Data, space: String) throws -> Snapshot {
        try snapshot(body, space: space, isolatingFailures: true)
    }

    private static func snapshot(_ body: Data, space: String, isolatingFailures: Bool) throws -> Snapshot {
        let data = try MeetProto.decode(body)
        var builder = SnapshotBuilder()
        builder.snapshot.resourceSpace = space
        let status = withUnsafeMutablePointer(to: &builder) { output in
            MeetDataBridge.read(data) { input in
                MeetDataBridge.read(Data(space.utf8)) { space in
                    kibble_meet_activity_snapshot(input, space, isolatingFailures, output, collect)
                }
            }
        }
        try MeetDataBridge.check(status)
        builder.snapshot.messages = builder.rows[3]
        builder.snapshot.polls = builder.rows[4]
        builder.snapshot.pollSeries = builder.rows[5]
        builder.snapshot.questions = builder.rows[6]
        builder.snapshot.questionSeries = builder.rows[7]
        builder.snapshot.users = builder.rows[9]
        return builder.snapshot
    }

    private struct SnapshotBuilder {
        var snapshot = Snapshot()
        var rows: [Int: [Data]] = [:]
    }

    private static let collect: KibbleMeetVisitActivityCollection = { output, value in
        guard let output, let row = value?.pointee, let field = Int(exactly: row.field) else { return }
        let result = output.assumingMemoryBound(to: SnapshotBuilder.self)
        switch Int(row.kind) {
        case KIBBLE_MEET_ACTIVITY_FULL:
            result.pointee.snapshot.versions[field] = row.version
            result.pointee.rows[field] = []
        case KIBBLE_MEET_ACTIVITY_ROW:
            guard let bytes = row.value.data else { return }
            let data = Data(bytes: bytes, count: row.value.len)
            switch field {
            case 1: result.pointee.snapshot.space = data
            case 8: result.pointee.snapshot.breakout = data
            default: result.pointee.rows[field, default: []].append(data)
            }
            if let name = MeetDataBridge.text(row.global_name) {
                result.pointee.snapshot.globalResources[field, default: []].insert(name)
            }
        case KIBBLE_MEET_ACTIVITY_UNAVAILABLE:
            result.pointee.snapshot.unavailableFields.insert(field)
        default:
            break
        }
    }

    static func isGlobalResource(_ name: String, field: Int) -> Bool {
        guard let field = UInt64(exactly: field) else { return false }
        return MeetDataBridge.read(Data(name.utf8)) { kibble_meet_activity_global($0, field) }
    }

    static func validBreakoutRoom(_ name: String, space: String) -> Bool {
        MeetDataBridge.read(Data(name.utf8)) { name in
            MeetDataBridge.read(Data(space.utf8)) { space in kibble_meet_activity_room_name(name, space) }
        }
    }

    static func fullVersion(_ data: Data) -> UInt64? {
        MeetDataBridge.read(data) { MeetDataBridge.value(kibble_meet_activity_collection_version($0)) }
    }

    public static func has(_ field: Int, _ data: Data) -> Bool {
        ProtoFieldScan.fields(in: data).fields.contains { $0.number == field }
    }

    public static func bytes(_ field: Int, _ data: Data) throws -> Data {
        try MeetProto.payload(field, data)
    }

    public static func repeated(_ field: Int, _ data: Data) -> [Data] {
        ProtoFieldScan.payloads(
            ofField: field,
            in: data
        )
    }

    public static func text(_ field: Int, _ data: Data) -> String? {
        guard let value = try? MeetProto.payload(field, data), value.count <= 16000,
              let text = String(data: value, encoding: .utf8), !text.contains("\0") else { return nil }
        return text
    }

    public static func number(_ field: Int, _ data: Data) -> UInt64? {
        try? MeetProto.value(field, data)
    }
}
