import ChatAPI
import Foundation
import KibbleHostFFI

extension NativeServiceEndpoint {
    func registerNotifications(device: ServiceDeviceID) throws -> AsyncStream<Void> {
        try Task.checkCancellation()
        return try withHost { pointer in
            let (stream, continuation) = AsyncStream<Void>.makeStream(bufferingPolicy: .bufferingNewest(1))
            let wake = NativeNotificationWake(continuation)
            let status = Data(device.rawValue.utf8).withHostBytes {
                kibble_host_register_notifications(pointer, $0, wake.retain())
            }
            guard status == KIBBLE_HOST_OK else { throw hostFailure(status) }
            return stream
        }
    }

    func unregisterNotifications() {
        _ = try? withHost { kibble_host_unregister_notifications($0) }
    }

    func notificationTargets() throws -> [NativeNotificationTarget] {
        let reply = try notificationExchange(.init(operation: "targets"))
        return try ServiceCodec.decode([NativeNotificationTarget].self, from: reply)
    }

    func nextNotification(_ target: NativeNotificationTarget, visibility: NotificationDeviceState) throws
        -> NativeNotificationPoll {
        let reply = try notificationExchange(.init(
            operation: "next", target: target, visibility: .init(visibility)
        ))
        return try ServiceCodec.decode(NativeNotificationPoll.self, from: reply)
    }

    func acknowledgeNotification(_ target: NativeNotificationTarget, sequence: Int64) throws {
        _ = try notificationExchange(.init(operation: "acknowledge", target: target, sequence: sequence))
    }

    private func notificationExchange(_ request: NativeNotificationRequest) throws -> Data {
        try Task.checkCancellation()
        return try withHost { pointer in
            let reply = NativeServiceFrame()
            let status = try ServiceCodec.encode(request).withHostBytes { bytes in
                reply.capture { output, user in kibble_host_notifications(pointer, bytes, output, user) }
            }
            return try reply.frame(status)
        }
    }
}
