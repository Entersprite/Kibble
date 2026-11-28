import ChatAPI

extension ChatService {
    /// Each returned step authorizes the following effect only after it succeeds.
    /// Commit and publish stay together on the actor turn.
    func runCleanup(_ plan: AccountRecovery.Cleanup, record: AccountRecord) async throws {
        for step in try AccountRecovery.steps(plan) {
            try await runCleanupStep(step, record: record)
        }
    }

    private func runCleanupStep(_ step: AccountRecovery.Step, record: AccountRecord) async throws {
        switch step {
        case .drainRuntime: await drainRuntime(record.id)
        case .confirmAuthenticationIntent: try registry.save(record)
        case .retireCredentials: try await providers.forgetCredentials(for: record)
        case .eraseTransfers: try transferFiles?.erase(record.id)
        case .eraseProjection: try storage.erase(record.id)
        case .requireSignIn:
            var required = record
            required.authenticationState = "required"
            try commitAccountState(required)
        case .commitRemovalIntent: try commitAccountState(record)
        case .finishLinks: try await finishLinksForRemoval(record)
        case .forgetSettings: try forgetSettings(record)
        case .completeRemoval: try completeRemoval(record.id)
        }
    }

    func commitAccountState(_ record: AccountRecord) throws {
        try registry.save(record)
        records[record.id] = record
        accountStateChanged()
    }

    func drainRuntime(_ id: ConnectedAccountID) async {
        if let runtime = runtimes[id] {
            await runtime.stop()
            runtimes[id] = nil
        }
    }

    private func forgetSettings(_ record: AccountRecord) throws {
        guard let forgetting = policies as? any AccountPolicyForgetting else {
            throw ServiceFailure.unsupportedOperation
        }
        try forgetting.forgetPolicy(for: record)
    }

    private func completeRemoval(_ id: ConnectedAccountID) throws {
        try registry.remove(id)
        records[id] = nil
        policyRevisions[id] = nil
        runtimeStatuses[id] = nil
        accountStateChanged()
    }
}
