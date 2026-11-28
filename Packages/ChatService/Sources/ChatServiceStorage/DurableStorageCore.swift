import ChatAPI
import ChatKit
import Foundation
import GRDB
internal import KibbleStorageFFI

enum DurableStorageCore {
    static func initializeAccount(proposedStream: String, in db: Database) throws -> Bool {
        let connection = try connection(db)
        let result = Data(proposedStream.utf8).withStorageBytes {
            kibble_storage_initialize_account(connection, $0)
        }
        try check(result.status)
        return result.rebuild_media
    }

    static func operation(_ id: ServiceOperationID, in db: Database) throws -> ServiceOperation? {
        let connection = try connection(db)
        let decode = OperationDecoder()
        defer { withExtendedLifetime(decode) {} }
        let status = Data(id.rawValue.utf8).withStorageBytes {
            kibble_storage_operation(
                connection,
                $0,
                Unmanaged.passUnretained(decode).toOpaque(),
                decodeOperation
            )
        }
        try check(status, codecError: decode.error)
        return decode.operation
    }

    static func reserve(
        _ accepted: ServiceOperation, intent: Data, limits: AccountRetentionLimits,
        clock: @escaping @Sendable () -> Date,
        in db: Database
    ) throws -> ServiceOperation {
        let connection = try connection(db)
        let decode = OperationDecoder(clock: clock)
        defer { withExtendedLifetime(decode) {} }
        let birth = birth(of: accepted.id)
        let bytes = try ServiceCodec.encode(accepted)
        let status = Data(accepted.id.rawValue.utf8).withStorageBytes { id in
            intent.withStorageBytes { intent in
                bytes.withStorageBytes { accepted in
                    kibble_storage_reserve(
                        connection,
                        KibbleStorageReserve(
                            id: id, intent: intent, accepted: accepted, birth: birth.time,
                            birth_kind: birth.kind
                        ),
                        nativeLimits(limits), Unmanaged.passUnretained(decode).toOpaque(),
                        decodeOperation, operationClock
                    )
                }
            }
        }
        try check(status, codecError: decode.error)
        return decode.operation ?? accepted
    }

    /// Returns true when the uncertainty marker must commit before the caller reports failure.
    static func finish(_ operation: ServiceOperation, maximumBytes: Int, in db: Database) throws -> Bool {
        let connection = try connection(db)
        let value = try ServiceCodec.encode(operation)
        let unknown = try ServiceCodec.encode(ServiceOperation(id: operation.id, state: "unknown"))
        let status = Data(operation.id.rawValue.utf8).withStorageBytes { id in
            value.withStorageBytes { value in
                unknown.withStorageBytes { unknown in
                    kibble_storage_finish(connection, id, value, unknown, Int64(maximumBytes))
                }
            }
        }
        if Int(status.code) == KIBBLE_STORAGE_UNCERTAIN {
            return true
        }
        try check(status)
        return false
    }

    static func recover(in db: Database) throws {
        let decode = OperationDecoder()
        defer { withExtendedLifetime(decode) {} }
        let status = try kibble_storage_recover(
            connection(db),
            Unmanaged.passUnretained(decode).toOpaque(),
            inspectOperation
        )
        try check(status, codecError: decode.error)
    }

    static func prune(_ limits: AccountRetentionLimits, now: TimeInterval, in db: Database) throws {
        try check(kibble_storage_prune(connection(db), nativeLimits(limits), now))
    }

    static func appendJournal(
        _ event: Data, live: Bool, retention: (count: Int, maximumAge: TimeInterval), now: TimeInterval,
        in db: Database
    ) throws {
        let connection = try connection(db)
        let status = event.withStorageBytes {
            kibble_storage_append_journal(
                connection,
                $0,
                live,
                Int64(retention.count),
                retention.maximumAge,
                now
            )
        }
        try check(status)
    }

    private static func birth(of id: ServiceOperationID) -> (kind: UInt32, time: TimeInterval) {
        birth(of: id.rawValue.hasPrefix("send:") ? String(id.rawValue.dropFirst(5)) : id.rawValue)
    }

    static func birth(of raw: String) -> (kind: UInt32, time: TimeInterval) {
        guard raw.hasPrefix("op1:") else { return (UInt32(KIBBLE_BIRTH_LEGACY), 0) }
        guard let date = ClientOperationID.createdAt(raw) else { return (UInt32(KIBBLE_BIRTH_INVALID), 0) }
        return (UInt32(KIBBLE_BIRTH_TIMED), date.timeIntervalSince1970)
    }

    static func connection(_ db: Database) throws -> OpaquePointer {
        guard let handle = db.sqliteConnection else { throw ServiceFailure.internalFailure }
        return handle
    }

    static func nativeLimits(_ limits: AccountRetentionLimits) -> KibbleStorageLimits {
        KibbleStorageLimits(
            maximum_age: limits.maximumAge, journal_bytes: Int64(limits.journalBytes),
            operation_count: Int64(limits.operationCount), operation_bytes: Int64(limits.operationBytes),
            legacy_operation_count: Int64(limits.legacyOperationCount)
        )
    }

    static func check(_ status: KibbleStorageStatus, codecError: (any Error)? = nil) throws {
        switch Int(status.code) {
        case KIBBLE_STORAGE_OK: return
        case KIBBLE_STORAGE_SQLITE: throw DatabaseError(resultCode: ResultCode(rawValue: status.sqlite_code))
        case KIBBLE_STORAGE_CODEC: throw codecError ?? ServiceFailure.internalFailure
        case KIBBLE_STORAGE_HISTORY_UNAVAILABLE:
            throw ChatError.decoding("History verification state is unavailable.")
        case KIBBLE_STORAGE_HISTORY_EXHAUSTED:
            throw ChatError.decoding("History verification state is exhausted.")
        case KIBBLE_STORAGE_PIN_SNAPSHOT_TOO_LARGE:
            throw ChatError.decoding("Pinned message snapshot is too large.")
        case KIBBLE_STORAGE_INCOMPATIBLE_VERSION:
            throw ServiceFailure.incompatibleVersion
        case KIBBLE_STORAGE_REVISION_CONFLICT:
            throw ServiceFailure.revisionConflict
        default: throw serviceFailures[Int(status.code)] ?? ServiceFailure.internalFailure
        }
    }

    private static let serviceFailures: [Int: ServiceFailure] = [
        KIBBLE_STORAGE_CONFLICT: .operationConflict,
        KIBBLE_STORAGE_UNKNOWN: .operationUnknown,
        KIBBLE_STORAGE_EXPIRED: .operationExpired,
        KIBBLE_STORAGE_INVALID: .invalidRequest,
        KIBBLE_STORAGE_OVERLOADED: .overloaded,
        KIBBLE_STORAGE_RESYNCHRONIZATION_REQUIRED: .resynchronizationRequired,
        KIBBLE_STORAGE_NOT_AUTHORIZED: .notAuthorized,
        KIBBLE_STORAGE_STALE_ACCOUNT: .staleAccount,
        KIBBLE_STORAGE_FRAME_TOO_LARGE: .frameTooLarge
    ]
}

/// Borrowed synchronously on the GRDB writer or reader queue. Retain owned
/// replacement bytes until Rust has consumed them or requests another row.
private final class OperationDecoder {
    let clock: (@Sendable () -> Date)?
    var operation: ServiceOperation?
    var error: (any Error)?
    var replacementID: NSData?
    var replacementValue: NSData?

    init(clock: (@Sendable () -> Date)? = nil) {
        self.clock = clock
    }

    func decode(_ bytes: KibbleStorageBytes) throws -> ServiceOperation {
        let data = bytes.data.map { Data(bytes: $0, count: bytes.count) } ?? Data()
        return try ServiceCodec.decode(ServiceOperation.self, from: data)
    }
}

private func operationClock(_ context: UnsafeMutableRawPointer?) -> TimeInterval {
    guard let context else { return .nan }
    let decoder = Unmanaged<OperationDecoder>.fromOpaque(context).takeUnretainedValue()
    return decoder.clock?().timeIntervalSince1970 ?? .nan
}

private func decodeOperation(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let decoder = Unmanaged<OperationDecoder>.fromOpaque(context).takeUnretainedValue()
    do {
        decoder.operation = try decoder.decode(bytes)
        return true
    } catch {
        decoder.error = error
        return false
    }
}

private func inspectOperation(
    _ context: UnsafeMutableRawPointer?,
    _ bytes: KibbleStorageBytes
) -> KibbleStorageReplacement {
    guard let context else { return KibbleStorageReplacement() }
    let decoder = Unmanaged<OperationDecoder>.fromOpaque(context).takeUnretainedValue()
    do {
        let operation = try decoder.decode(bytes)
        guard operation.state == "dispatching" else {
            return KibbleStorageReplacement(
                id: KibbleStorageBytes(),
                value: KibbleStorageBytes(),
                valid: true
            )
        }
        let id = Data(operation.id.rawValue.utf8) as NSData
        let value = try ServiceCodec.encode(ServiceOperation(id: operation.id, state: "unknown")) as NSData
        decoder.replacementID = id
        decoder.replacementValue = value
        return KibbleStorageReplacement(id: id.storageBytes, value: value.storageBytes, valid: true)
    } catch {
        decoder.error = error
        return KibbleStorageReplacement()
    }
}

extension Data {
    func withStorageBytes<Result>(_ body: (KibbleStorageBytes) -> Result) -> Result {
        withUnsafeBytes { (bytes: UnsafeRawBufferPointer) in
            body(KibbleStorageBytes(data: bytes.bindMemory(to: UInt8.self).baseAddress, count: bytes.count))
        }
    }
}

extension Optional where Wrapped == Data {
    func withOptionalStorageBytes<Result>(_ body: (KibbleStorageOptionalBytes) -> Result) -> Result {
        guard let bytes = self else { return body(KibbleStorageOptionalBytes()) }
        return bytes.withStorageBytes { body(KibbleStorageOptionalBytes(bytes: $0, present: true)) }
    }
}

extension KibbleStorageBytes {
    var string: String {
        String(decoding: UnsafeBufferPointer(start: data, count: count), as: UTF8.self)
    }
}

func equivalentStorageIDs(_ stored: KibbleStorageBytes, _ incoming: KibbleStorageBytes) -> Bool {
    stored.string == incoming.string
}

extension NSData {
    var storageBytes: KibbleStorageBytes {
        KibbleStorageBytes(data: bytes.assumingMemoryBound(to: UInt8.self), count: length)
    }
}
