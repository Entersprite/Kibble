import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func appendNotification(
        _ conversation: Conversation.ID, message: Message.ID?, position: Date?, in db: Database
    ) throws {
        let connection = try connection(db)
        try check(Data(conversation.rawValue.utf8).withStorageBytes { conversation in
            message.map { Data($0.rawValue.utf8) }.withOptionalStorageBytes { message in
                kibble_storage_append_notification(
                    connection, conversation, message, position?.timeIntervalSince1970 ?? 0, position != nil
                )
            }
        })
    }

    static func initializeNotifications(for device: ServiceDeviceID, in db: Database) throws {
        let connection = try connection(db)
        try check(Data(device.rawValue.utf8).withStorageBytes {
            kibble_storage_initialize_notifications(connection, $0)
        })
    }

    static func notifications(
        for device: ServiceDeviceID, in db: Database
    ) throws -> ServiceNotificationPage {
        let connection = try connection(db)
        let decoder = NotificationDecoder()
        defer { withExtendedLifetime(decoder) {} }
        let result = Data(device.rawValue.utf8).withStorageBytes {
            kibble_storage_notifications(
                connection, $0, Unmanaged.passUnretained(decoder).toOpaque(), readItem
            )
        }
        try check(result.status)
        return ServiceNotificationPage(
            items: decoder.items, checkpoint: result.page.checkpoint, reset: result.page.reset
        )
    }

    static func acknowledgeNotifications(
        for device: ServiceDeviceID, through sequence: Int64, in db: Database
    ) throws {
        let connection = try connection(db)
        try check(Data(device.rawValue.utf8).withStorageBytes {
            kibble_storage_acknowledge_notifications(connection, $0, sequence)
        })
    }
}

private final class NotificationDecoder {
    var items: [ServiceNotificationItem] = []
}

private func readItem(_ context: UnsafeMutableRawPointer?, _ item: KibbleStorageNotification) -> Bool {
    guard let context else { return false }
    let decoder = Unmanaged<NotificationDecoder>.fromOpaque(context).takeUnretainedValue()
    decoder.items.append(ServiceNotificationItem(
        sequence: item.sequence, conversation: .init(item.conversation.string),
        message: item.message.present ? .init(item.message.bytes.string) : nil,
        readPosition: item.has_position ? Date(timeIntervalSince1970: item.position) : nil
    ))
    return true
}
