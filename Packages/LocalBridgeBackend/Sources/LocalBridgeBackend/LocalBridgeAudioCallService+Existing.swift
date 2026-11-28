import ChatKit
import Foundation
import GChatBridgeCore

/// Direct-call work dispatched by the account service to a trusted media driver.
public struct HostedDirectCall: Sendable {
    let recipient: AudioCallRecipient
    let beforeRing: (@MainActor @Sendable () async throws -> Void)?
    let incoming: Bool

    public init(
        recipient: AudioCallRecipient, beforeRing: (@MainActor @Sendable () async throws -> Void)?,
        incoming: Bool = false
    ) {
        self.recipient = recipient
        self.beforeRing = beforeRing
        self.incoming = incoming
    }
}

extension LocalBridgeAudioCallService: ExistingAudioCallService {
    public var canJoinExistingCalls: Bool {
        true
    }

    public func joinExisting(to recipient: AudioCallRecipient, callID: UUID) async throws {
        guard !hasCall, operation == nil, !isStopping,
              let person = people.values.first(where: { Self.recipient($0) == recipient }) else {
            throw ChatError.unsupported(capability: "joinExistingAudioCall")
        }
        try await runDirectCall(to: recipient, callID: callID) {
            try await self.trial.prepareExisting(person: person.id)
        }
    }

    public func joinHostedDirect(
        at url: URL, callID: UUID, direct: HostedDirectCall, resolution: HostedMeetingResolution,
        signaling: @escaping HostedMeetRPC
    ) async throws {
        let recipient = direct.recipient
        let conversation = recipient.conversationID.rawValue
        guard !hasCall, operation == nil, !isStopping, conversation.hasPrefix("dm/"),
              conversation.count > 3 else { throw CancellationError() }
        let target = MeetDMCallTrial.Target(
            conversationID: recipient.conversationID,
            dmID: String(conversation.dropFirst(3)), calleeID: recipient.memberID.rawValue
        )
        guard !direct.incoming || direct.beforeRing == nil else { throw CancellationError() }
        let hosted = HostedMeeting(
            resolution: resolution, signaling: .init(rpc: signaling),
            directTarget: target, permitsInvitation: direct.beforeRing != nil, incoming: direct.incoming
        )
        let scope = sessionScope
        try await runDirectCall(
            to: recipient, callID: callID, direction: direct.incoming ? .incoming : .outgoing,
            beforeRing: direct.beforeRing
        ) {
            try await self.trial.prepareHostedMeetingContext()
            try self.checkSession(scope)
            return try await self.trial.prepareMeetingLink(url, hosted: hosted)
        }
    }
}
