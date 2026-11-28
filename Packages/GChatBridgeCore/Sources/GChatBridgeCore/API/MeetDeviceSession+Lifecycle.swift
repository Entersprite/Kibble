import Foundation

extension MeetDeviceSession {
    func exchangeDevice(
        _ intent: MeetDeviceTransition, legacyBody: () throws -> Data
    ) async throws -> HTTPResponse {
        guard let deviceExchange = client.deviceExchange else {
            return try await send(
                intent.method, body: legacyBody(), isDevice: intent.deviceExtension,
                timeout: .milliseconds(intent.timeoutMilliseconds)
            )
        }
        guard let value = token.value else { throw MeetCallClientError.missingMeetingToken }
        let response = try await deviceExchange(intent, value)
        absorb(response.headers)
        return try MeetCallClient.accepted(response)
    }

    func requestRegistration(mediaSession: String, supportsWaitingRoom: Bool) async throws -> HTTPResponse {
        let waitingRoom = supportsWaitingRoom && !presentation
        do {
            return try await exchangeDevice(.init(
                .register, mediaSession: mediaSession, presentation: presentation,
                supportsWaitingRoom: waitingRoom
            )) {
                try MeetDeviceWire.create(
                    space: space.name, mediaSession: mediaSession, incomingInvitation: incomingInvitation,
                    supportsWaitingRoom: waitingRoom
                )
            }
        } catch let MeetCallClientError.httpStatus(403, refusal) where refusal.isUnsupportedCaptureLock {
            registration = .refused
            throw MeetDeviceSessionError.captureLockUnsupported
        }
    }
}
