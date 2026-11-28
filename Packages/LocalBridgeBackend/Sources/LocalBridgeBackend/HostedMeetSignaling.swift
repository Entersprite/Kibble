import Foundation
import GChatBridgeCore

/// The private platform-to-service provider request. The service supplies
/// authentication, destination, and shell configuration for the active ticket.
public struct HostedMeetRequest: Encodable, Sendable {
    let method: String
    let token: String?
    let deviceExtension: Bool
    let timeoutMilliseconds: Int64
    var transition: MeetDeviceTransition?
}

public struct HostedMeetResponse: Decodable, Sendable {
    let status: Int
    let token: String?
    let debugId: String?
    let etag: String?
}

public typealias HostedMeetRPC = @Sendable (HostedMeetRequest, Data) async throws -> (
    HostedMeetResponse,
    Data
)

struct HostedMeetSignaling: Sendable {
    let rpc: HostedMeetRPC

    func device(_ intent: MeetDeviceTransition, token: String) async throws -> HTTPResponse {
        try Task.checkCancellation()
        let operation = HostedMeetRequest(
            method: intent.method, token: token, deviceExtension: intent.deviceExtension,
            timeoutMilliseconds: intent.timeoutMilliseconds,
            transition: intent
        )
        let (response, body) = try await Task.detached { try await rpc(operation, Data()) }.value
        return Self.http(response, body: body, url: nil)
    }

    func send(_ request: HTTPRequest) async throws -> HTTPResponse {
        let prefix = "/$rpc/google.rtc.meetings.v1."
        let path = request.url.path
        guard request.method == .post, request.url.scheme == "https", request.url.host == "meet.google.com",
              path.hasPrefix(prefix), request.timeout > .zero, request.timeout <= .seconds(20) else {
            throw MeetCallWire.WireError.invalidIdentifier
        }
        let duration = request.timeout.components
        let milliseconds = duration.seconds * 1000 + duration.attoseconds / 1_000_000_000_000_000
        let operation = HostedMeetRequest(
            method: String(path.dropFirst(prefix.count)),
            token: request.headers["x-goog-meeting-token"],
            deviceExtension: request.headers["x-goog-ext-174067345-bin"] != nil,
            timeoutMilliseconds: max(1, milliseconds)
        )
        let payload = request.body ?? Data()
        let response: HostedMeetResponse
        let body: Data
        if operation.method == "MeetingDeviceService/CreateMeetingDevice" ||
            operation.method == "MeetingDeviceService/UpdateMeetingDevice" ||
            operation.method == "MeetingInviteService/CreateMeetingInvite" {
            try Task.checkCancellation()
            // The driver needs the receipt to leave or cancel during teardown.
            (response, body) = try await Task.detached { try await rpc(operation, payload) }.value
        } else {
            (response, body) = try await rpc(operation, payload)
        }
        return Self.http(response, body: body, url: request.url)
    }

    private static func http(_ response: HostedMeetResponse, body: Data, url: URL?) -> HTTPResponse {
        let headers = [
            ("x-goog-meeting-token", response.token),
            ("x-goog-meeting-debugid", response.debugId),
            ("ETag", response.etag)
        ].compactMap { name, value in value.map { (name, $0) } }
        return HTTPResponse(
            status: response.status,
            headers: HTTPHeaders(headers),
            body: body,
            url: url
        )
    }
}
