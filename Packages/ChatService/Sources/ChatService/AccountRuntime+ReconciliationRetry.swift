import ChatKit
import Foundation

extension AccountRuntime {
    /// Admission pressure and invalidated query snapshots can settle during
    /// startup. Retry bounded read-only work before reporting refresh failure.
    func reconcileBackground(
        resource: ResourceSyncStatus.Resource = .directory, conversation: Conversation.ID? = nil,
        _ operation: () async throws -> Void
    ) async {
        var attempt = 0
        while !Task.isCancelled, !stopped, !quarantinedForSubscription {
            do {
                try await operation()
                return
            } catch {
                guard let delay = RuntimeLifecycle.reconciliationDelay(after: error, attempt: attempt) else {
                    await reconciliationFailed(error, resource: resource, conversation: conversation)
                    return
                }
                do { try await Task.sleep(for: delay) } catch { return }
                attempt += 1
            }
        }
    }
}
