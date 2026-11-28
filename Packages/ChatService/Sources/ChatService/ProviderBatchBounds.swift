import ChatAPI
import ChatKit
import Foundation
internal import KibbleServiceFFI

package enum ProviderBatchBounds {
    static func validateIngress(_ batch: ProviderEventBatch) throws {
        guard kibble_provider_accepts_ingress(
            batch.events.count, batch.directory?.conversations.count ?? 0,
            batch.directory?.removedIDs.count ?? 0, checkpoints(batch)
        ) else { throw ServiceFailure.frameTooLarge }
    }

    package static func validateCanonicalCount(_ count: Int, for batch: ProviderEventBatch) throws {
        guard kibble_provider_accepts_storage(batch.id.utf8.count, count, checkpoints(batch))
        else { throw ServiceFailure.frameTooLarge }
    }

    package static func validateEncodedEvents(_ events: [Data]) throws {
        guard kibble_provider_fits_projection(events.reduce(0) { $0 + $1.count })
        else { throw ServiceFailure.frameTooLarge }
    }

    private static func checkpoints(_ batch: ProviderEventBatch) -> KibbleProviderCheckpoints {
        KibbleProviderCheckpoints(
            previous_bytes: batch.previousCheckpoint?.count ?? 0, next_bytes: batch.checkpoint?.count ?? 0
        )
    }
}
