import Foundation
internal import KibbleCoreFFI

/// Adapts the portable WebChannel requests to the host's HTTP transport.
public struct ChannelRequests: Sendable {
    public let endpoints: ChatEndpoints

    public init(endpoints: ChatEndpoints) {
        self.endpoints = endpoints
    }

    static let channelReferer = "https://chat.google.com/"

    public func register() -> HTTPRequest {
        build(KIBBLE_CHANNEL_REQUEST_REGISTER)
    }

    /// The handshake's first response head contains the session identifier.
    public func handshake(rid: Int, zx: String) -> HTTPRequest {
        build(KIBBLE_CHANNEL_REQUEST_HANDSHAKE, rid: rid, value: zx)
    }

    public func acknowledge(sid: String, aid: Int, zx: String) -> HTTPRequest {
        build(KIBBLE_CHANNEL_REQUEST_ACKNOWLEDGE, sid: sid, aid: aid, value: zx)
    }

    /// Post the client state for the current session.
    public func ping(sid: String, aid: Int, rid: Int, ofs: Int, active: Bool = true) -> HTTPRequest? {
        build(KIBBLE_CHANNEL_REQUEST_PING, sid: sid, aid: aid, rid: rid, offset: ofs, active: active)
    }

    /// Receive activity for the open group on this channel.
    public func subscribe(group: GroupId, sid: String, aid: Int, rid: Int, ofs: Int) -> HTTPRequest? {
        var subscription = GroupSubscriptionEvent()
        subscription.groupIds = [group]
        var event = StreamEventsRequest()
        event.groupSubscriptionEvent = subscription
        guard let payload = try? PBLiteEncoder.encodeJSON(event) else { return nil }
        return build(
            KIBBLE_CHANNEL_REQUEST_SUBSCRIBE, sid: sid, aid: aid, rid: rid, offset: ofs,
            value: String(decoding: payload, as: UTF8.self)
        )
    }

    /// Reopen the long poll using the highest fully processed array as the AID.
    public func reopen(sid: String, aid: Int, zx: String) -> HTTPRequest {
        build(KIBBLE_CHANNEL_REQUEST_REOPEN, sid: sid, aid: aid, value: zx)
    }

    private func build(
        _ kind: Int, sid: String = "", aid: Int = 0, rid: Int = 0, offset: Int = 0,
        value: String = "", active: Bool = true
    ) -> HTTPRequest {
        let parts = ChannelRequestParts()
        let context = Unmanaged.passUnretained(parts).toOpaque()
        let written = Array(sid.utf8).withUnsafeBufferPointer { sidBytes in
            Array(value.utf8).withUnsafeBufferPointer { valueBytes in
                var fields = KibbleChannelRequestFields(
                    sid: KibbleChannelRequestText(bytes: sidBytes.baseAddress, len: sidBytes.count),
                    value: KibbleChannelRequestText(bytes: valueBytes.baseAddress, len: valueBytes.count),
                    aid: Int64(aid), rid: Int64(rid), offset: Int64(offset), kind: UInt8(kind), active: active
                )
                return kibble_channel_write_request(&fields, context, appendChannelRequest)
            }
        }
        precondition(written, "The WebChannel request requires a known kind and UTF-8 data")
        let url = endpoints.base.appendingPathComponent(parts.path)
        var components = URLComponents(url: url, resolvingAgainstBaseURL: false)!
        components.percentEncodedQuery = String(decoding: parts.query, as: UTF8.self)
        var headers = [("referer", Self.channelReferer), ("User-Agent", endpoints.userAgent)]
        if let contentType = parts.contentType {
            headers.append(("Content-Type", contentType))
        }
        return HTTPRequest(
            method: parts.body == nil ? .get : .post,
            url: components.url!, headers: HTTPHeaders(headers), body: parts.body, traceLabel: parts.label
        )
    }
}

private final class ChannelRequestParts {
    var path = ""
    var label: String?
    var contentType: String?
    var query = Data()
    var body: Data?
}

private func appendChannelRequest(
    _ context: UnsafeMutableRawPointer?, _ part: UInt8, _ bytes: UnsafePointer<UInt8>?, _ count: Int
) {
    guard let context, let bytes else { return }
    let request = Unmanaged<ChannelRequestParts>.fromOpaque(context).takeUnretainedValue()
    let buffer = UnsafeBufferPointer(start: bytes, count: count)
    switch Int(part) {
    case KIBBLE_CHANNEL_REQUEST_PATH: request.path = String(decoding: buffer, as: UTF8.self)
    case KIBBLE_CHANNEL_REQUEST_LABEL: request.label = String(decoding: buffer, as: UTF8.self)
    case KIBBLE_CHANNEL_REQUEST_CONTENT_TYPE: request.contentType = String(decoding: buffer, as: UTF8.self)
    case KIBBLE_CHANNEL_REQUEST_QUERY: request.query.append(buffer)
    case KIBBLE_CHANNEL_REQUEST_BODY:
        if request.body == nil { request.body = Data() }
        request.body?.append(buffer)
    default: preconditionFailure("Unexpected WebChannel request segment")
    }
}
