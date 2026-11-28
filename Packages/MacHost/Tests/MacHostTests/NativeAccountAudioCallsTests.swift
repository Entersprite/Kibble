import ChatAPI
import ChatKit
import Foundation
import LocalBridgeBackend
import Testing
@testable import MacHost

/// A real account's calls reach the service through this adapter, so it must
/// offer every port the native service has: without them the service reports
/// no Join and no group or space calls, and the window offers neither.
struct NativeAccountAudioCallsTests {
    @Test func theAccountAdapterOffersJoinAndConversationCallsLikeItsSource() {
        #expect(LocalBridgeAudioCallService.self is any ExistingAudioCallService.Type)
        #expect(LocalBridgeAudioCallService.self is any ConversationAudioCallService.Type)
        #expect(NativeAccountAudioCalls.self is any ExistingAudioCallService.Type)
        #expect(NativeAccountAudioCalls.self is any ConversationAudioCallService.Type)
    }

    @MainActor @Test func theAccountAdapterForwardsTheMeetingTitlePreviewPort() async throws {
        let store = KeychainCredentialStore(storage: EmptyCallSecrets(), account: "test")
        let binding = NativeAccountCallBinding()
        let source = LocalBridgeAudioCallService(
            trial: MeetDMCallTrial(store: store), mediaFactory: { binding.makeMedia() }
        )
        let adapter: any MeetingLinkAudioCallService = NativeAccountAudioCalls(
            source: source, binding: binding
        )
        let url = try #require(URL(string: "https://meet.google.com/abc-defg-hij"))

        #expect(adapter.canPreviewMeetingLinks)
        await #expect(throws: ChatError.unsupported(capability: "callSessionNotReady")) {
            try await adapter.previewMeetingTitle(at: url)
        }

        source.beginStopping()
        #expect(!adapter.canPreviewMeetingLinks)
        await #expect(throws: CancellationError.self) {
            try await adapter.previewMeetingTitle(at: url)
        }
    }

    @MainActor @Test func hostedCallsReuseThePresentationBindingBeforeAndAfterMedia() async {
        let bindings = NativeAccountCallBindings()
        let account = ConnectedAccountID("hosted")
        let revision = ServiceAccountRevision("current")
        let summary = AccountSummary(
            id: account, selfID: Member.ID("self"), label: "Test", connection: .connected,
            revision: revision
        )
        #expect(bindings.binding(for: summary) == nil)

        let presentation = bindings.hostedBinding(account: account, revision: revision)
        #expect(presentation.video.isAvailable)
        let owner = UUID()
        presentation.admissionOwner = owner

        let media = bindings.hostedBinding(account: account, revision: revision)
        #expect(media === presentation)
        await media.retireMedia()
        #expect(bindings.binding(for: summary) === presentation)
        #expect(presentation.admissionOwner == owner)
        #expect(presentation.video.isAvailable)

        let old = bindings.hostedBinding(account: account, revision: ServiceAccountRevision("old"))
        #expect(old !== presentation)
        #expect(bindings.binding(for: summary) === presentation)
    }
}

private struct EmptyCallSecrets: SecretStorage {
    func read(account _: String) -> Data? {
        nil
    }

    func write(_: Data, account _: String) {}
    func delete(account _: String) {}
}
