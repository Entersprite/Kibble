import ChatAPI
import ChatKit
import Foundation

extension AccountRuntime {
    func start() {
        guard let epoch = beginStartup() else { return }
        startup = Task { [weak self, providerStarts, instanceID] in
            var attempt = 1
            while !Task.isCancelled {
                do { try await providerStarts.acquire(instanceID) } catch { return }
                let delay = await self?.connectAtStartup(epoch: epoch, attempt: attempt)
                await providerStarts.release(instanceID)
                guard let delay else { return }
                // A sleeping account leaves admission available to other accounts.
                do { try await Task.sleep(for: delay) } catch { return }
                attempt += 1
            }
        }
    }

    private func connectAtStartup(epoch: RuntimeEpoch, attempt: Int) async -> Duration? {
        guard isCurrent(epoch) else { return nil }
        do {
            if backend == nil {
                let provider = try await factory.makeProvider(for: record)
                guard await install(provider, epoch: epoch) else {
                    await provider.discard()
                    return nil
                }
            }
            guard let backend, isCurrent(epoch) else { return nil }
            if let source = checkpointedBackend,
               let storage = storage as? any ServiceProviderCheckpointStorage {
                try await source.connect(resumingProviderCheckpoint: storage.providerCheckpoint())
            } else {
                try await backend.connect()
            }
            // A noncooperative connect can settle after stop began to drain it.
            if !isCurrent(epoch) {
                await backend.disconnect()
            } else if checkpointedBackend == nil {
                requestWorldRefresh()
            }
            return nil
        } catch {
            return await handleStartupFailure(error, epoch: epoch, attempt: attempt)
        }
    }

    private func handleStartupFailure(
        _ error: any Error, epoch: RuntimeEpoch, attempt: Int
    ) async -> Duration? {
        guard isCurrent(epoch) else { return nil }
        switch RuntimeLifecycle.startupFailure(error, installed: backend != nil, attempt: attempt) {
        case let .retry(delay):
            await reportStartupRetry(attempt: attempt)
            return isCurrent(epoch) ? delay : nil
        case .quarantine:
            await quarantine(.authentication)
        case .report:
            await reportStartupFailure(error)
        }
        return nil
    }

    private func reportStartupRetry(attempt: Int) async {
        do {
            try appendAndPublish(
                .connectionStateChanged(.reconnecting(attempt: attempt, issue: nil, detail: nil)),
                live: false
            )
            await publishProviderStatus()
        } catch {
            await quarantine(.storage)
        }
    }

    private func reportStartupFailure(_ error: any Error) async {
        let failure = serviceFailure(error)
        let safe = failure.details.flatMap { try? ServiceCodec.decode(ChatError.self, from: $0) }
            ?? .unknown("The account could not connect.")
        do {
            try appendAndPublish(.backendError(safe), live: false)
            try appendAndPublish(.connectionStateChanged(.disconnected(reason: nil, issue: nil)), live: false)
            await publishProviderStatus()
        } catch {
            await quarantine(.storage)
        }
    }
}
