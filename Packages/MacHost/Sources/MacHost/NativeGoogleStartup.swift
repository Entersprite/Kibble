import ChatAPI
import Foundation

typealias NativeGooglePreparation = @Sendable (NativeGoogleStartTarget, NativeServiceEndpoint)
    async throws -> Void

/// Runs the platform preparation jobs for accounts currently selected by Rust.
actor NativeGoogleStartup {
    private struct Preparation {
        let target: NativeGoogleStartTarget
        let task: Task<Void, Never>
    }

    private weak var endpoint: NativeServiceEndpoint?
    private let prepare: NativeGooglePreparation
    private var pump: Task<Void, Never>?
    private var preparing: [ConnectedAccountID: Preparation] = [:]
    private var retryAt: [ConnectedAccountID: (NativeGoogleStartTarget, ContinuousClock.Instant)] = [:]

    init(endpoint: NativeServiceEndpoint, prepare: @escaping NativeGooglePreparation) {
        self.endpoint = endpoint
        self.prepare = prepare
    }

    func start() {
        guard pump == nil else { return }
        pump = Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                await self.refresh()
                try? await Task.sleep(for: .milliseconds(250))
            }
        }
    }

    func cancelPreparation(for account: ConnectedAccountID) async {
        guard let preparation = preparing[account] else { return }
        preparation.task.cancel()
        await preparation.task.value
    }

    func stop() async {
        pump?.cancel()
        let pending = Array(preparing.values)
        for preparation in pending { preparation.task.cancel() }
        await pump?.value
        for preparation in pending { await preparation.task.value }
        pump = nil
        retryAt.removeAll()
    }

    private func refresh() async {
        guard let endpoint, let targets = try? await endpoint.googleStartTargets(), !Task.isCancelled else {
            return
        }
        let current = Set(targets)
        retryAt = retryAt.filter { current.contains($0.value.0) }
        for job in preparing.values where !current.contains(job.target) {
            job.task.cancel()
        }
        for target in targets where preparing.count < 4 && canPrepare(target) {
            let task = Task { [weak self, prepare] in
                try? await prepare(target, endpoint)
                await self?.finished(target)
            }
            preparing[target.account] = Preparation(target: target, task: task)
        }
    }

    private func canPrepare(_ target: NativeGoogleStartTarget) -> Bool {
        guard preparing[target.account] == nil else { return false }
        guard let (_, due) = retryAt[target.account] else { return true }
        return due <= .now
    }

    private func finished(_ target: NativeGoogleStartTarget) {
        preparing[target.account] = nil
        retryAt[target.account] = (target, ContinuousClock.now + .seconds(3))
    }
}
