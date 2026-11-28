import ChatAPI
import ChatKit
import Foundation

extension ChatService {
    func runtimeFailed(_ id: ConnectedAccountID, generation: String, instanceID: UUID, fault: RuntimeFault) {
        guard var record = records[id] else { return }
        switch recoveryIncident(record, generation: generation, instanceID: instanceID, fault: fault) {
        case .ignore: return
        case .deferUntilChangeFinishes:
            deferredFaults[id] = RuntimeIncident(generation: generation, instanceID: instanceID, fault: fault)
        case .eraseAuthentication:
            record.authenticationState = "erasing"
            records[id] = record
            accountStateChanged()
            try? registry.save(record)
            scheduleAuthenticationRecovery(record)
        case .stopRuntime:
            maintenance[id] = Task {
                defer { maintenance[id] = nil }
                changing.insert(id)
                defer { finishChange(id) }
                await drainRuntime(id)
            }
        }
    }

    func restoreAuthenticationRecovery() {
        for record in records.values where AccountRecovery.restore(record) == .eraseAuthentication {
            scheduleAuthenticationRecovery(record)
        }
    }

    private func scheduleAuthenticationRecovery(_ record: AccountRecord) {
        guard maintenance[record.id] == nil else { return }
        maintenance[record.id] = Task {
            defer { maintenance[record.id] = nil }
            try? await completeAuthenticationRecovery(record.id, generation: record.credentialGeneration)
        }
    }

    private func completeAuthenticationRecovery(_ id: ConnectedAccountID, generation: String) async throws {
        guard let record = records[id],
              AccountRecovery.canErase(record, generation: generation, changing: changing.contains(id)) else {
            throw ServiceFailure.overloaded
        }
        changing.insert(id)
        defer { finishChange(id) }
        try await runCleanup(.authentication, record: record)
    }

    /// Signing out takes the path an expired session takes: credentials and
    /// service files are erased, the record, its settings, position and profile
    /// stay, and only the same identity can sign back in (`verifyLink`).
    func signOut(_ record: AccountRecord) async throws -> AccountSummary {
        try await requestAuthenticationRecovery(record, signOut: true)
    }

    func retryAuthenticationRecovery(_ record: AccountRecord) async throws -> AccountSummary {
        try await requestAuthenticationRecovery(record, signOut: false)
    }

    private func requestAuthenticationRecovery(
        _ record: AccountRecord, signOut: Bool
    ) async throws -> AccountSummary {
        let busy = changing.contains(record.id) || maintenance[record.id] != nil
        let action = try AccountRecovery.authentication(record, signOut: signOut, busy: busy)
        switch action {
        case .beginErasure:
            var signingOut = record
            signingOut.authenticationState = "erasing"
            try commitAccountState(signingOut)
            scheduleAuthenticationRecovery(signingOut)
        case .resumeErasure: scheduleAuthenticationRecovery(record)
        case .restartRuntime: try await restartRuntime(record)
        case .alreadyRequired: break
        }
        if signOut || action == .resumeErasure {
            await maintenance[record.id]?.value
        }
        guard let current = records[record.id] else { throw ServiceFailure.accountNotFound }
        guard current.authenticationState != "erasing" else { throw ServiceFailure.accountCleanupPending }
        return accountSummary(current)
    }

    private func restartRuntime(_ record: AccountRecord) async throws {
        guard !changing.contains(record.id), !shuttingDown else { throw ServiceFailure.overloaded }
        guard record.isEnabled else { return }
        changing.insert(record.id)
        defer { finishChange(record.id) }
        await drainRuntime(record.id)
        guard !shuttingDown else { return }
        let runtime = try makeRuntime(record)
        runtimes[record.id] = runtime
        await runtime.start()
    }
}
