import ChatAPI
import ChatKit
import Foundation
import KibbleHostFFI
import LocalBridgeBackend

struct NativeCallDevice: Encodable, Sendable {
    let principal: ServicePrincipalID
    let device: ServiceDeviceID
}

struct NativeCallWork: Decodable, Sendable {
    enum Kind: String, Decodable { case join, mute, interaction, stop }
    enum InteractionKind: String, Decodable { case hand, invite, activity }

    struct Interaction: Decodable, Sendable {
        let kind: InteractionKind
        var raised: Bool?
        var memberID: Member.ID?
        var activity: CallActivity?
    }

    struct Direct: Decodable, Sendable {
        let recipient: AudioCallRecipient
        let ring: Bool
        let incoming: Bool?
    }

    let ticket: UUID
    let command: UUID
    let kind: Kind
    var account: ConnectedAccountID?
    var revision: ServiceAccountRevision?
    var selfID: Member.ID?
    var credentialGeneration: String?
    var callID: UUID?
    var url: URL?
    var media: MeetingJoinMedia?
    var resolution: HostedMeetingResolution?
    var conversation: ConversationCallTarget?
    var direct: Direct?
    var muted: Bool?
    var action: Interaction?
}

struct NativeCallReport: Encodable, Sendable {
    enum Kind: String, Encodable { case outcome, progress, audioReady, participants, interaction, closed }

    let ticket: UUID
    let kind: Kind
    var command: UUID?
    var accepted: Bool?
    var phase: AudioCallPhase?
    var muted: Bool?
    var admission: CallAdmission?
    var title: String?
    var remoteMuted: Bool?
    var failed: Bool?
    var callID: UUID?
    var participants: [CallParticipantDevice]?
    var interaction: CallInteractionState?
}

extension NativeServiceEndpoint {
    func registerCallDriver(_ device: NativeCallDevice) throws -> AsyncStream<Void> {
        let input = try ServiceCodec.encode(device)
        return try withHost { pointer in
            let updates = AsyncStream.makeStream(of: Void.self, bufferingPolicy: .bufferingNewest(1))
            let wake = NativeNotificationWake(updates.continuation)
            let result = input.withHostBytes { kibble_host_register_call_driver(pointer, $0, wake.retain()) }
            guard result == KIBBLE_HOST_OK else { throw hostFailure(result) }
            return updates.stream
        }
    }

    func nextCallWork(_ device: NativeCallDevice) throws -> NativeCallWork? {
        let input = try ServiceCodec.encode(device)
        return try withHost { pointer in
            let result = NativeServiceFrame()
            let status = input.withHostBytes { bytes in
                result.capture { output, user in kibble_host_next_call_work(pointer, bytes, output, user) }
            }
            return try ServiceCodec.decode(NativeCallWork?.self, from: result.frame(status))
        }
    }

    func callSignaling(
        _ request: HostedMeetRequest, body: Data, device: NativeCallDevice, ticket: UUID
    ) async throws -> (HostedMeetResponse, Data) {
        struct Header: Encodable {
            let device: NativeCallDevice
            let ticket: UUID
            let request: HostedMeetRequest
        }
        try Task.checkCancellation()
        let input = try ServiceCodec.encode(Header(device: device, ticket: ticket, request: request))
        let pending = try withHost { pointer in
            var resultPointer: OpaquePointer?
            let result = NativeServiceFrame()
            let status = input.withHostBytes { header in
                body.withHostBytes { body in
                    result.capture { output, user in
                        kibble_host_call_signaling_start(pointer, header, body, &resultPointer, output, user)
                    }
                }
            }
            guard status == KIBBLE_HOST_OK else { throw result.failure(status) }
            guard let resultPointer else { throw ServiceFailure.invalidResponse }
            return NativePendingRequest(resultPointer)
        }
        let frame = try await waitForBinaryReply(pending)
        return try (ServiceCodec.decode(HostedMeetResponse.self, from: frame.header), frame.body)
    }

    func reportCallWork(_ report: NativeCallReport, device: NativeCallDevice) async throws {
        let scope = try ServiceCodec.encode(device)
        let data = try ServiceCodec.encode(report)
        while true {
            try Task.checkCancellation()
            let status = try withHost { pointer in
                scope.withHostBytes { scopeBytes in
                    data.withHostBytes { kibble_host_report_call_work(pointer, scopeBytes, $0) }
                }
            }
            if Int(status) == KIBBLE_HOST_OVERLOADED {
                try await Task.sleep(for: .milliseconds(5))
            } else {
                guard status == KIBBLE_HOST_OK else { throw hostFailure(status) }
                return
            }
        }
    }

    func unregisterCallDriver(_ device: NativeCallDevice) async {
        guard let data = try? ServiceCodec.encode(device) else { return }
        while true {
            let status = try? withHost { pointer in
                data.withHostBytes { kibble_host_unregister_call_driver(pointer, $0) }
            }
            guard let status, Int(status) == KIBBLE_HOST_OVERLOADED else { return }
            try? await Task.sleep(for: .milliseconds(5))
        }
    }
}
