import ChatAPI
import Foundation
import KibbleHostFFI

enum NativeEventStream {
    static func open(initial: Data, source: NativeEventSource) -> AsyncThrowingStream<Data, any Error> {
        let (stream, continuation) = AsyncThrowingStream<Data, any Error>.makeStream(
            bufferingPolicy: .bufferingOldest(8)
        )
        continuation.yield(initial)
        let task = Task {
            let failure: (any Error)?
            do {
                try await forward(source, into: continuation)
                failure = nil
            } catch {
                failure = error
            }
            await source.close()
            continuation.finish(throwing: failure)
        }
        continuation.onTermination = { _ in task.cancel() }
        return stream
    }

    private static func forward(
        _ source: NativeEventSource, into continuation: AsyncThrowingStream<Data, any Error>.Continuation
    ) async throws {
        while !Task.isCancelled {
            switch try await source.next() {
            case .pending:
                try await Task.sleep(for: .milliseconds(20))
            case .closed:
                return
            case let .frame(frame):
                switch continuation.yield(frame) {
                case .enqueued: break
                case .dropped: throw ServiceFailure.resynchronizationRequired
                case .terminated: return
                @unknown default: throw ServiceFailure.invalidResponse
                }
            }
        }
    }
}

actor NativeEventSource {
    enum Poll: Sendable {
        case pending
        case frame(Data)
        case closed
    }

    private var handle: NativeEventHandle?

    init(_ handle: NativeEventHandle) {
        self.handle = handle
    }

    func next() throws -> Poll {
        try Task.checkCancellation()
        guard let handle else { return .closed }
        let result = NativeServiceFrame()
        let status = result.capture { kibble_host_events_next(handle.pointer, $0, $1) }
        switch Int(status) {
        case KIBBLE_HOST_EVENTS_PENDING: return .pending
        case KIBBLE_HOST_EVENTS_CLOSED: return .closed
        default: return try .frame(result.frame(status))
        }
    }

    func close() {
        handle = nil
    }
}

// The opaque pointer moves from the opening actor into one event source actor.
// Only that actor polls it and ARC defers native close until the last use ends.
final class NativeEventHandle: @unchecked Sendable {
    fileprivate let pointer: OpaquePointer

    init(_ pointer: OpaquePointer) {
        self.pointer = pointer
    }

    deinit {
        kibble_host_events_close(pointer)
    }
}
