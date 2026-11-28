import ChatKit
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func providerCheckpoint(in db: Database) throws -> Data? {
        let checkpoint = CheckpointDecoder()
        defer { withExtendedLifetime(checkpoint) {} }
        try check(kibble_storage_provider_checkpoint(
            connection(db), Unmanaged.passUnretained(checkpoint).toOpaque(), assignCheckpoint
        ))
        return checkpoint.bytes
    }

    static func checkProviderBatch(_ batch: ProviderEventBatch, in db: Database) throws -> Bool {
        let connection = try connection(db)
        let status = withStorageBatch(batch) {
            kibble_storage_check_provider_batch(connection, $0, equivalentStorageIDs)
        }
        if Int(status.code) == KIBBLE_STORAGE_DUPLICATE { return false }
        try check(status)
        return true
    }

    static func commitProviderCheckpoint(_ batch: ProviderEventBatch, in db: Database) throws {
        let connection = try connection(db)
        try check(withStorageBatch(batch) { kibble_storage_commit_provider_checkpoint(connection, $0) })
    }

    static func accepts(_ incoming: Message, after current: Message) -> Bool {
        kibble_storage_accepts_message_version(messageVersion(current), messageVersion(incoming))
    }

    private static func messageVersion(_ message: Message) -> KibbleStorageMessageVersion {
        KibbleStorageMessageVersion(
            edited_at: message.editedAt?.timeIntervalSinceReferenceDate ?? 0,
            has_edit: message.editedAt != nil,
            deleted: message.isDeleted
        )
    }

    private static func withStorageBatch<Result>(
        _ batch: ProviderEventBatch, _ body: (KibbleStorageProviderBatch) -> Result
    ) -> Result {
        Data(batch.id.utf8).withStorageBytes { id in
            batch.previousCheckpoint.withOptionalStorageBytes { previous in
                batch.checkpoint.withOptionalStorageBytes { checkpoint in
                    body(KibbleStorageProviderBatch(id: id, previous: previous, checkpoint: checkpoint))
                }
            }
        }
    }
}

private final class CheckpointDecoder {
    var bytes: Data?
}

private func assignCheckpoint(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let checkpoint = Unmanaged<CheckpointDecoder>.fromOpaque(context).takeUnretainedValue()
    checkpoint.bytes = bytes.data.map { Data(bytes: $0, count: bytes.count) } ?? Data()
    return true
}
