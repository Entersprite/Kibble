import Foundation
import GChatBridgeCore

/// The embedded service's private, in-memory provider result.
public struct HostedMeetingResolution: Decodable, Sendable {
    let apiKey: String
    let accountIndex: Int
    let referer: URL
    let rtcClientId: String
    let debugId: String
    let streamApplication: UInt64?
    let streamClientVersion: String?
    let spaceResponse: String
    let token: String

    func configuration(userAgent: String) throws -> MeetCallConfiguration {
        guard let configuration = MeetCallConfiguration(
            apiKey: apiKey, accountIndex: accountIndex, referer: referer, userAgent: userAgent,
            rtcClientID: rtcClientId, debugID: debugId,
            streamApplication: streamApplication, streamClientVersion: streamClientVersion
        ) else { throw MeetCallBootstrapError.invalidRTCClientMetadata }
        return configuration
    }
}

struct HostedMeeting: Sendable {
    let resolution: HostedMeetingResolution
    let signaling: HostedMeetSignaling
    var directTarget: MeetDMCallTrial.Target?
    var permitsInvitation = false
    var incoming = false
}

public extension MeetDMCallTrial {
    internal func prepareHostedMeetingContext() async throws {
        let current = generation
        let stored = try await loadStoredSession()
        try await ensureCurrent(stored)
        try ensureGeneration(current)
        context = Context(
            stored: stored, credentials: liveCredentials(for: stored), push: nil, pushDiagnostics: []
        )
    }

    func createMeetingLink() async throws -> URL {
        guard let context else { throw MeetDMCallTrialError.signedOut }
        try await ensureCurrent(context.stored)
        let client = try await loadCallClient(context)
        try await ensureMeetingLinkContext(context)
        let url = try await client.createMeetingLink()
        try await ensureMeetingLinkContext(context)
        return url
    }

    private func ensureMeetingLinkContext(_ expected: Context) async throws {
        try await ensureCurrent(expected.stored)
        try Task.checkCancellation()
        guard context?.credentials === expected.credentials else { throw MeetDMCallTrialError.superseded }
    }

    internal func previewMeetingTitle(_ link: MeetJoinLink) async throws -> String? {
        guard let context else { throw MeetDMCallTrialError.signedOut }
        try await ensureMeetingLinkContext(context)
        let client = try await loadCallClient(context)
        try await ensureMeetingLinkContext(context)
        let call = try await client.resolveExisting(code: link.code)
        try await ensureMeetingLinkContext(context)
        guard (try? MeetJoinLink(call.space.url)) == link else { return nil }
        let title = try await client.fetchMeetingAgendaTitle(call)
        try await ensureMeetingLinkContext(context)
        return title
    }

    internal func meetingAgendaTitle(preparedID: UUID) async throws -> String? {
        guard let prepared, prepared.ticket == preparedID else { return nil }
        try await ensureMeetingLinkContext(prepared.context)
        try ensureGeneration(prepared.generation)
        guard self.prepared?.ticket == preparedID else { return nil }
        let title = try await prepared.client.fetchMeetingAgendaTitle(prepared.call)
        try await ensureMeetingLinkContext(prepared.context)
        try ensureGeneration(prepared.generation)
        return self.prepared?.ticket == preparedID ? title : nil
    }

    func prepareMeetingLink(_ url: URL) async throws -> PreparedMeetDMCall {
        try await prepareMeetingLink(url, hosted: nil)
    }

    internal func prepareMeetingLink(
        _ url: URL, hosted: HostedMeeting?
    ) async throws -> PreparedMeetDMCall {
        let link = try MeetJoinLink(url)
        await endNativeCall()
        prepared = nil
        generation += 1
        let current = generation
        lines.append("Meeting link preparation: checking the current account")
        do {
            guard let context else { throw MeetDMCallTrialError.signedOut }
            try await ensureCurrent(context.stored)
            try ensureGeneration(current)
            let client: MeetCallClient
            let call: MeetResolvedCall
            if let hosted {
                let resolution = hosted.resolution
                client = try MeetCallClient(
                    configuration: resolution.configuration(userAgent: endpoints.userAgent),
                    exchange: hosted.signaling.send,
                    deviceExchange: hosted.signaling.device
                )
                call = try client.resumeResolvedLink(
                    response: Data(resolution.spaceResponse.utf8), token: resolution.token,
                    expected: link, isIncoming: hosted.incoming
                )
            } else {
                client = try await loadCallClient(context, generation: current)
                lines.append("ResolveMeetingSpace: public meeting link started (value withheld)")
                call = try await client.resolveExisting(code: link.code)
            }
            guard (try? MeetJoinLink(call.space.url)) == link else { throw MeetDMCallTrialError.callChanged }
            lines.append("ResolveMeetingSpace: public meeting link accepted (value withheld)")
            try await ensureCurrent(context.stored)
            try ensureGeneration(current)
            let ticket = UUID()
            prepared = Prepared(
                ticket: ticket, generation: current, target: hosted?.directTarget,
                context: context, client: client, call: call, ownerReportedBrowserJoin: false,
                permitsInvitation: hosted?.permitsInvitation == true,
                isConversationCall: hosted?.directTarget == nil
            )
            return PreparedMeetDMCall(id: ticket, url: call.space.url)
        } catch {
            if generation == current {
                lines.append("Meeting link preparation: " + Self.errorDescription(error))
            }
            throw error
        }
    }
}
