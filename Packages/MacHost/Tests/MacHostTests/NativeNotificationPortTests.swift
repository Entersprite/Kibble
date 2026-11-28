import ChatAPI
import Foundation
@testable import MacHost
import Testing

@Suite(.timeLimit(.minutes(1)))
struct NativeNotificationPortTests {
    @Test func rustWakesTheExistingMacHostAndReleasesItsRegistration() async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let endpoint = try NativeServiceEndpoint(directory: directory)
        let wakes = try await endpoint.registerNotifications(device: .init("test-device"))
        var iterator = wakes.makeAsyncIterator()
        #expect(await iterator.next() != nil)
        #expect(try await endpoint.notificationTargets().isEmpty)
        await #expect(throws: ServiceFailure.revisionConflict) {
            try await endpoint.registerNotifications(device: .init("unregistered-device"))
        }
        await endpoint.unregisterNotifications()
        #expect(await iterator.next() == nil)
        await endpoint.shutdown()
    }
}
