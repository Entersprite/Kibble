import Foundation
internal import KibbleCoreFFI

/// Where the channel is.
public enum ChannelPhase: Sendable, Hashable {
    case idle
    case registering
    case handshaking
    /// The long poll is open and delivering.
    case listening(sid: String)
    /// The previous poll ended and a new one has been asked for. Ordinary: the
    /// poll closes on its own within seconds of the handshake (§3.5).
    case reopening(sid: String)
    /// The socket died and a fresh registration has been asked for. `attempt`
    /// counts from 1, matching `ChatKit.ConnectionState.reconnecting(attempt:)`
    /// so a host can forward the number without re-basing it.
    case reconnecting(attempt: Int)
    case failed(ChannelFailure)
    case closed

    public var isFailed: Bool {
        if case .failed = self {
            return true
        }
        return false
    }

    /// Whether the machine will still respond to anything.
    var isTerminal: Bool {
        switch self {
        case .failed, .closed: true
        default: false
        }
    }

    var sid: String? {
        switch self {
        case let .listening(sid), let .reopening(sid): sid
        default: nil
        }
    }
}

/// Something that happened.
///
/// Facts, not resources: the driver reads the socket and reports what it saw,
/// so this side needs no network, no clock and no randomness.
public enum ChannelInput: Sendable {
    case connect
    /// `register` completed. Its body is not inspected — the reference does not
    /// either, and what it is actually for is the rotated `COMPASS`.
    case registered
    /// A long-poll response's *head* arrived. `initialResponse` is the
    /// `X-HTTP-Initial-Response` header, which is where a SID comes from.
    case streamOpened(status: Int, initialResponse: String?)
    /// A raw read off the socket. Not a chunk: boundaries are this machine's
    /// problem.
    case body(Data)
    /// The response body ended. Ordinary, not an error.
    case bodyEnded
    case failed(ChannelFailure)
    /// The driver has waited out the backoff and is ready to start again.
    /// Separate from `.connect` because `connect()` is single-flight from
    /// `.idle` and a reconnect is not starting from nothing - it is resuming
    /// from a known-dead socket.
    case retry
    case disconnect
}

/// What the driver should do next.
///
/// **Intents rather than built requests.** A `.reopen` becomes a URL with a
/// fresh cache-buster in the driver, which keeps this side free of randomness
/// and leaves `ChannelRequests` the only place a URL is spelled out.
public enum ChannelEffect: Sendable, Hashable {
    case register
    case handshake
    /// Post the initial client-state ping without opening another backchannel.
    case sendInitialPing(sid: String, aid: Int)
    case reopen(sid: String, aid: Int)
    /// Wait, then send `.retry`. The delay lives in the driver: this side
    /// carries no clock and no randomness, which is `ChannelInput`'s stated
    /// contract and the reason the reducer is testable without waiting.
    case reconnect(attempt: Int, failure: ChannelFailure? = nil)
    /// Wait for the network to come back, then send `.retry`.
    ///
    /// Distinct from `.reconnect` because it is a different *kind* of wait,
    /// and choosing between them is policy rather than mechanism - which is
    /// why it is decided here and performed by the driver. The device has told
    /// us there is no network, so a timer would spend requests to learn
    /// nothing; the driver waits on a reachability signal instead, with a
    /// bounded fallback so that a monitor which never fires cannot deadlock
    /// the channel.
    case awaitNetwork(attempt: Int)
    case deliver([ChannelArray])
    case report(ChannelFailure)
    case finished
}

/// The channel's state.
public struct ChannelState: Sendable {
    public fileprivate(set) var phase: ChannelPhase = .idle

    /// The highest array handed to the consumer, and therefore what the next
    /// reopen sends as `AID`.
    ///
    /// It advances when arrays are delivered rather than when they are
    /// received, which is the reference's rule and the safe direction: an `AID`
    /// that is too low costs a resend, one that is too high loses events
    /// silently.
    public fileprivate(set) var highestProcessedAid = 0

    /// Consecutive failed connection attempts.
    ///
    /// Reset by a body that **ends cleanly**, not by one that merely opens.
    /// The difference is the whole bound. A stream that opens is only a
    /// promise; a stream that ends the way §3.5 says a healthy poll ends -
    /// within seconds, on its own - is proof the channel worked. Resetting on
    /// the promise made the ladder unbounded for the one failure that matters:
    /// register + handshake reach HTTP 200 with a SID, the body then dies
    /// rather than ending, and every cycle cleared the budget it had just
    /// spent. That is ~5 requests a second against a real account, forever,
    /// and a middlebox, a VPN or a machine that sleeps and wakes all produce
    /// it.
    ///
    /// A healthy channel still never exhausts its budget, because it reaches
    /// `bodyEnded` every few seconds. One that drops once an hour resets on
    /// the first clean close after each recovery. One that never closes
    /// cleanly no longer stops after four - that bound was itself the bug the
    /// repo owner reported (an outage longer than about eight seconds never
    /// recovered): the ladder now keeps climbing to `RetryPolicy`'s 32-second
    /// ceiling and holds there, under two requests a minute, rather than
    /// giving up. See `ChannelFailure.isRecoverable` and the Rust lifecycle reducer.
    public fileprivate(set) var attempt = 0

    /// Framing state for the *current* stream. Reset on every reopen: a partial
    /// chunk belongs to the body it started in, and prepending it to the next
    /// one would desynchronise the framing from there on.
    private var parser = ChunkParser()

    public init() {}
}

/// Applies the Rust decision to Swift's session ID, typed diagnostics and payloads.
public enum ChannelReducer {
    public static func reduce(_ state: inout ChannelState, _ input: ChannelInput) -> [ChannelEffect] {
        guard !state.phase.isTerminal else { return [] }

        switch input {
        case let .body(data):
            return state.receive(data)
        case let .streamOpened(status, initialResponse):
            return state.open(status: status, initialResponse: initialResponse)
        case let .failed(failure):
            return state.transition(KIBBLE_CHANNEL_FAILURE, failure: failure)
        case .connect:
            return state.transition(KIBBLE_CHANNEL_CONNECT)
        case .registered:
            return state.transition(KIBBLE_CHANNEL_REGISTERED)
        case .bodyEnded:
            return state.transition(KIBBLE_CHANNEL_BODY_ENDED)
        case .retry:
            return state.transition(KIBBLE_CHANNEL_RETRY)
        case .disconnect:
            return state.transition(KIBBLE_CHANNEL_DISCONNECT)
        }
    }
}

private extension ChannelState {
    var snapshot: KibbleChannelSnapshot {
        KibbleChannelSnapshot(aid: Int64(highestProcessedAid), attempt: Int64(attempt), phase: phase.native)
    }

    mutating func transition(_ tag: Int, failure: ChannelFailure? = nil) -> [ChannelEffect] {
        let command = KibbleChannelCommand(
            failure: failure?.native ?? KibbleChannelFailureFacts(), tag: UInt8(tag), identity: 0
        )
        return apply(kibble_channel_advance(snapshot, command), detail: failure)
    }

    mutating func open(status: Int, initialResponse: String?) -> [ChannelEffect] {
        let incoming = status == 200 ? initialResponse.flatMap {
            try? ChannelChunk.sid(inInitialResponse: $0)
        } : nil
        let identity = if let incoming {
            incoming == phase.sid ? KIBBLE_CHANNEL_SESSION_CONTINUES : KIBBLE_CHANNEL_SESSION_NEW
        } else {
            initialResponse == nil ? KIBBLE_CHANNEL_HEADER_MISSING : KIBBLE_CHANNEL_HEADER_INVALID
        }
        let command = KibbleChannelCommand(
            failure: KibbleChannelFailureFacts(
                status: Int64(status), kind: UInt8(KIBBLE_CHANNEL_HTTP_STATUS)
            ),
            tag: UInt8(KIBBLE_CHANNEL_STREAM_OPENED), identity: UInt8(identity)
        )
        return apply(kibble_channel_advance(snapshot, command), sid: incoming)
    }

    mutating func receive(_ data: Data) -> [ChannelEffect] {
        guard case .listening = phase else { return [] }
        let arrays: [ChannelArray]
        do {
            arrays = try parser.chunks(from: data).flatMap { try ChannelChunk.arrays(in: $0) }
        } catch {
            return transition(KIBBLE_CHANNEL_FAILURE, failure: .malformedChunk(String(describing: error)))
        }
        guard !arrays.isEmpty else { return [] }
        let state = snapshot
        let decision = arrays.map(\.native).withUnsafeBufferPointer { entries in
            kibble_channel_receive(state, entries.baseAddress, entries.count)
        }
        return apply(decision, arrays: arrays)
    }

    mutating func apply(
        _ decision: KibbleChannelDecision,
        sid: String? = nil, detail: ChannelFailure? = nil, arrays: [ChannelArray] = []
    ) -> [ChannelEffect] {
        let session = sid ?? phase.sid
        let failure = decision.failure.typed(detail: detail)
        highestProcessedAid = Int(decision.state.aid)
        attempt = Int(decision.state.attempt)
        if decision.reset_framing != 0 {
            parser = ChunkParser()
        }
        phase = ChannelPhase(native: decision.state.phase, sid: session, attempt: attempt, failure: failure)
        let effects = decision.lifecycleEffects(sid: session, failure: failure)
        guard decision.delivered > 0 else { return effects }
        return [.deliver(Array(arrays.prefix(decision.delivered)))] + effects
    }
}

private extension KibbleChannelDecision {
    func lifecycleEffects(sid: String?, failure: ChannelFailure?) -> [ChannelEffect] {
        switch Int(effect) {
        case KIBBLE_CHANNEL_REGISTER: [.register]
        case KIBBLE_CHANNEL_HANDSHAKE: [.handshake]
        case KIBBLE_CHANNEL_INITIAL_PING: [.sendInitialPing(sid: sid.requiredSID, aid: 0)]
        case KIBBLE_CHANNEL_REOPEN: [.reopen(sid: sid.requiredSID, aid: Int(state.aid))]
        case KIBBLE_CHANNEL_RECONNECT: [.reconnect(attempt: Int(state.attempt), failure: failure)]
        case KIBBLE_CHANNEL_WAIT_FOR_NETWORK: [.awaitNetwork(attempt: Int(state.attempt))]
        case KIBBLE_CHANNEL_TERMINATE: [.report(failure.requiredFailure), .finished]
        case KIBBLE_CHANNEL_FINISH: [.finished]
        default: []
        }
    }
}

private extension ChannelPhase {
    var native: UInt8 {
        let tag = switch self {
        case .idle: KIBBLE_CHANNEL_IDLE
        case .registering: KIBBLE_CHANNEL_REGISTERING
        case .handshaking: KIBBLE_CHANNEL_HANDSHAKING
        case .listening: KIBBLE_CHANNEL_LISTENING
        case .reopening: KIBBLE_CHANNEL_REOPENING
        case .reconnecting: KIBBLE_CHANNEL_RECONNECTING
        case .failed: KIBBLE_CHANNEL_FAILED
        case .closed: KIBBLE_CHANNEL_CLOSED
        }
        return UInt8(tag)
    }

    init(native: UInt8, sid: String?, attempt: Int, failure: ChannelFailure?) {
        self = switch Int(native) {
        case KIBBLE_CHANNEL_IDLE: .idle
        case KIBBLE_CHANNEL_REGISTERING: .registering
        case KIBBLE_CHANNEL_HANDSHAKING: .handshaking
        case KIBBLE_CHANNEL_LISTENING: .listening(sid: sid.requiredSID)
        case KIBBLE_CHANNEL_REOPENING: .reopening(sid: sid.requiredSID)
        case KIBBLE_CHANNEL_RECONNECTING: .reconnecting(attempt: attempt)
        case KIBBLE_CHANNEL_FAILED: .failed(failure.requiredFailure)
        default: .closed
        }
    }
}

private extension Optional where Wrapped == String {
    var requiredSID: String {
        guard let self else { preconditionFailure("A live channel requires its session ID") }
        return self
    }
}

private extension Optional where Wrapped == ChannelFailure {
    var requiredFailure: ChannelFailure {
        guard let self else { preconditionFailure("A failed channel requires its failure") }
        return self
    }
}

private extension ChannelArray {
    var native: KibbleChannelEntry {
        let control = switch data {
        case .array([.string("close")]): KIBBLE_CHANNEL_CLOSE_CONTROL
        case .array([.string("stop")]): KIBBLE_CHANNEL_STOP_CONTROL
        default: KIBBLE_CHANNEL_DATA
        }
        return KibbleChannelEntry(aid: Int64(aid), control: UInt8(control))
    }
}

private extension KibbleChannelFailureFacts {
    func typed(detail: ChannelFailure?) -> ChannelFailure? {
        switch Int(kind) {
        case KIBBLE_CHANNEL_HTTP_STATUS: .unexpectedStatus(Int(status))
        case KIBBLE_CHANNEL_SERVER_CLOSE: .serverClosed
        case KIBBLE_CHANNEL_SERVER_STOP: .serverStopped
        case KIBBLE_CHANNEL_MISSING_SID: .noSessionIdentifier
        case KIBBLE_CHANNEL_MALFORMED, KIBBLE_CHANNEL_TRANSPORT, KIBBLE_CHANNEL_OFFLINE: detail
        default: nil
        }
    }
}
