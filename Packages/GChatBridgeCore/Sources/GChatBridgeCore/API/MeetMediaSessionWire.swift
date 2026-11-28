import Foundation
internal import KibbleCoreFFI

/// Media sessions use structured protobuf configuration, not a string-valued
/// SDP RPC. The native offer/answer converter must supply this schema.
public enum MeetMediaSessionWire {
    public struct Session: Sendable {
        public let name: String
        public let serverConfiguration: Data
    }

    /// Source: FH field 3 is client config; csf field 1 is the MediaSession.
    public static func create(clientConfiguration: Data) throws -> Data {
        var request = Data()
        let status = withUnsafeMutablePointer(to: &request) { target in
            MeetDataBridge.read(clientConfiguration) {
                kibble_meet_media_write($0, target, MeetDataBridge.append)
            }
        }
        try MeetDataBridge.check(status)
        return request
    }

    /// Response field 2 is server config. Field 3 echoes the submitted client
    /// config and must never be mistaken for the remote configuration.
    public static func session(from body: Data) throws -> Session {
        let data = try MeetProto.decode(body)
        let session: Session? = MeetDataBridge.read(data) {
            let parts = kibble_meet_media_read($0)
            guard let name = MeetDataBridge.text(parts.name), let bytes = parts.server_configuration.data
            else { return nil }
            return Session(name: name, serverConfiguration: Data(
                bytes: bytes, count: parts.server_configuration.len
            ))
        }
        guard let session else { throw MeetCallWire.WireError.malformedResponse }
        return session
    }
}
