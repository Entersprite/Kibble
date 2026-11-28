import Foundation
internal import KibbleCoreFFI

public enum MeetActivityDataWire {
    public enum MessageError: Error, Sendable { case rejected }
    public enum ChatRecipient: UInt64, Sendable {
        case everyone = 0, waitingRoom = 2
    }

    public struct Reaction: Sendable {
        public let emoji: String
        public let device: String
        public let displayName: String
    }

    public static let emoji = ["❤️", "👍", "🎉", "👏", "😂", "😮", "😢", "🤔", "👎"]

    public static func reaction(_ emoji: String, sequence: UInt64) throws -> Data {
        try MeetDataBridge.write(KIBBLE_MEET_WRITE_REACTION, sequence: sequence, first: emoji)
    }

    public static func reactions(_ data: Data) throws -> [Reaction] {
        var reactions: [Reaction] = []
        let status = withUnsafeMutablePointer(to: &reactions) { output in
            MeetDataBridge.read(data) { input in
                kibble_meet_reactions(input, output) { context, emoji, device, name in
                    guard let context, let emoji = MeetDataBridge.text(emoji),
                          let device = MeetDataBridge.text(device),
                          let name = MeetDataBridge.text(name) else { return }
                    context.assumingMemoryBound(to: [Reaction].self).pointee.append(Reaction(
                        emoji: emoji, device: device, displayName: name
                    ))
                }
            }
        }
        try MeetDataBridge.check(status)
        return reactions
    }

    public static func chat(
        _ text: String, sequence: UInt64, recipient: ChatRecipient = .everyone
    ) throws -> Data {
        try MeetDataBridge.write(
            KIBBLE_MEET_WRITE_CHAT, sequence: sequence, option: recipient == .waitingRoom, first: text
        )
    }

    public static func isChatResponse(_ data: Data, sequence: UInt64) -> Bool {
        MeetDataBridge.read(data) { kibble_meet_chat_matches($0, sequence) }
    }

    public static func chatResponse(
        _ data: Data, sequence: UInt64, recipient: ChatRecipient = .everyone
    ) throws -> Data {
        let reply = MeetDataBridge.read(data) {
            kibble_meet_chat_read($0, sequence, recipient == .waitingRoom)
        }
        try MeetDataBridge.check(reply.status, rejection: MessageError.rejected)
        let start = data.startIndex + reply.create_start
        return data[start ..< start + reply.create_len]
    }

    public static func chatResponseShape(_ data: Data, sequence: UInt64) -> String {
        let reply = MeetDataBridge.read(data) { kibble_meet_chat_read($0, sequence, false) }
        guard reply.matched else { return "no addressed status" }
        let status = min(reply.provider_status, 99)
        guard reply.has_create else { return "status=\(status); no create message" }
        let type = MeetDataBridge.value(reply.create_type).map { String(min($0, 99)) } ?? "omitted"
        let recipient = MeetDataBridge.value(reply.create_recipient).map { String(min($0, 99)) } ?? "omitted"
        return "status=\(status); type=\(type); recipient=\(recipient)"
    }

    public static func chatCreateRevision(_ data: Data, sequence: UInt64) -> UInt64? {
        MeetDataBridge
            .read(data) { MeetDataBridge.value(kibble_meet_chat_read($0, sequence, false).create_revision) }
    }

    public static func updateChatPin(name: String, pinned: Bool, sequence: UInt64) throws -> Data {
        try MeetDataBridge.write(KIBBLE_MEET_WRITE_PIN, sequence: sequence, option: pinned, first: name)
    }

    public static func publicChatPin(in message: Data) -> Bool? {
        MeetDataBridge.value(facts(message).pin).map { $0 != 0 }
    }

    public static func isPublicChatText(_ message: Data) -> Bool {
        facts(message).public_text
    }

    public static func chatTimestamp(_ message: Data) -> Date? {
        let snapshot = facts(message)
        return MeetDataBridge.value(snapshot.seconds).map {
            Date(timeIntervalSince1970: Double($0) + Double(snapshot.nanos) / 1_000_000_000)
        }
    }

    public static func isWaitingRoomChatText(_ message: Data) -> Bool {
        facts(message).waiting_text
    }

    public static func chatPinRevision(
        _ data: Data, sequence: UInt64, name: String, pinned: Bool
    ) throws -> UInt64? {
        let reply = MeetDataBridge.read(data) { data in
            MeetDataBridge.read(Data(name.utf8)) { kibble_meet_chat_pin(data, sequence, $0, pinned) }
        }
        try MeetDataBridge.check(reply.status, rejection: MessageError.rejected)
        return MeetDataBridge.value(reply.revision)
    }

    private static func facts(_ message: Data) -> KibbleMeetMessageFacts {
        MeetDataBridge.read(message, kibble_meet_message_facts)
    }
}
