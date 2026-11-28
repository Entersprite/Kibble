import ChatAPI
import ChatKit
import Foundation

extension ChatService {
    private func pruneLinkHistory() throws {
        guard let history = registry as? any AccountLinkHistoryStore else { return }
        for id in try history.pruneLinkHistory() {
            links[id] = nil
        }
    }

    func restoreLinks() {
        guard linkCustody != nil else { return }
        for link in links.values {
            let action = AccountLinkFlow.restore(link, now: Date())
            guard action != .ignore else { continue }
            linkTasks[link.id] = Task {
                defer { linkTasks[link.id] = nil }
                return try await advanceLink(link.id, cancel: action == .cancel)
            }
        }
    }

    func routeLink(_ request: ServiceRequest, context: ServiceSessionContext) async throws -> JSONValue {
        guard context.canLinkAccounts else { throw ServiceFailure.notAuthorized }
        guard linkCustody != nil,
              registry is any AccountLinkRegistry else { throw ServiceFailure.unsupportedOperation }
        switch request.operation {
        case BeginAccountLink.operation:
            await expirePendingLinks()
            try pruneLinkHistory()
            return try ServiceCodec.value(beginLink(
                request.decodePayload(BeginAccountLink.self),
                context: context
            ))
        case GetAccountLink.operation:
            let id = try request.decodePayload(GetAccountLink.self).linkID
            return try ServiceCodec.value(ownedLink(id, context: context).summary)
        case CompleteAccountLink.operation:
            let id = try request.decodePayload(CompleteAccountLink.self).linkID
            _ = try ownedLink(id, context: context)
            return try await ServiceCodec.value(runLink(id, cancel: false))
        case CancelAccountLink.operation:
            let id = try request.decodePayload(CancelAccountLink.self).linkID
            _ = try ownedLink(id, context: context)
            if let work = linkTasks[id] {
                work.cancel()
                _ = await work.result
            }
            return try await ServiceCodec.value(runLink(id, cancel: true))
        default: throw ServiceFailure.unsupportedOperation
        }
    }

    /// Host-only capture setup. Shared clients only receive AccountLinkSummary.
    public func captureIntent(
        _ id: AccountLinkID,
        context: ServiceSessionContext
    ) throws -> AccountLinkRecord {
        guard context.canLinkAccounts, !shuttingDown else { throw ServiceFailure.notAuthorized }
        let link = try ownedLink(id, context: context)
        if let target = link.targetAccountID,
           let record = records[target] {
            try checkLinkAuthentication(record)
        }
        guard AccountLinkFlow.canCapture(link, now: Date()) else { throw ServiceFailure.invalidRequest }
        return link
    }

    private func ownedLink(_ id: AccountLinkID, context: ServiceSessionContext) throws -> AccountLinkRecord {
        guard let link = links[id], link.principalID == context.principalID,
              link.deviceID == context.deviceID else { throw ServiceFailure.notAuthorized }
        if let target = link.targetAccountID,
           !context.allowsAccount(target) {
            throw ServiceFailure.notAuthorized
        }
        return link
    }

    private func expirePendingLinks() async {
        let expired = links.values.filter { AccountLinkFlow.expiredCapture($0, now: Date()) }
        for link in expired where linkTasks[link.id] == nil {
            _ = try? await runLink(link.id, cancel: true)
        }
    }

    private func beginLink(
        _ payload: BeginAccountLink,
        context: ServiceSessionContext
    ) throws -> AccountLinkSummary {
        if let prior = links.values.first(where: {
            $0.operationID == payload.operationID && $0.principalID == context.principalID && $0
                .deviceID == context.deviceID
        }) {
            guard prior.targetAccountID == payload.targetAccountID
            else { throw ServiceFailure.operationConflict }
            _ = try ownedLink(prior.id, context: context)
            return prior.summary
        }
        try (registry as? any AccountLinkHistoryStore)?.admitNewLinkOperation(
            payload.operationID, principal: context.principalID
        )
        let active = links.values.filter {
            $0.principalID == context.principalID && !AccountLinkFlow.isTerminal($0)
        }
        guard active.count < 8 else { throw ServiceFailure.overloaded }
        var target: AccountRecord?
        if let id = payload.targetAccountID {
            guard context.allowsAccount(id), let record = records[id],
                  record.principalID == context.principalID,
                  !record.isRemoving else { throw ServiceFailure.notAuthorized }
            try checkLinkAuthentication(record)
            target = record
        }
        let link = try AccountLinkRecord(
            id: AccountLinkID(UUID().uuidString), operationID: payload.operationID,
            principalID: context.principalID, deviceID: context.deviceID, targetAccountID: target?.id,
            accountID: target?.id ?? ConnectedAccountID(UUID().uuidString), generation: UUID().uuidString,
            previousGeneration: target?.credentialGeneration, expiresAt: Date().addingTimeInterval(1200),
            label: target?.label ?? "Account",
            removalRevision: (registry as? any AccountLinkRegistry)?.removalRevision()
        )
        try saveLink(link)
        return link.summary
    }

    func runLink(_ id: AccountLinkID, cancel: Bool) async throws -> AccountLinkSummary {
        guard linkTasks[id] == nil else { throw ServiceFailure.overloaded }
        let work = Task {
            defer { linkTasks[id] = nil }
            return try await advanceLink(id, cancel: cancel)
        }
        linkTasks[id] = work
        return try await withTaskCancellationHandler { try await work.value } onCancel: { work.cancel() }
    }

    private func saveLink(_ link: AccountLinkRecord) throws {
        guard let registry = registry as? any AccountLinkRegistry
        else { throw ServiceFailure.unsupportedOperation }
        try registry.saveLink(link)
        links[link.id] = link
        accountStateChanged()
    }

    func advanceLink(_ id: AccountLinkID, cancel: Bool) async throws -> AccountLinkSummary {
        guard let link = links[id], let custody = linkCustody else { throw ServiceFailure.invalidRequest }
        let ready: AccountLinkRecord
        switch AccountLinkFlow.advance(link, cancel: cancel, now: Date()) {
        case .returnSummary: return link.summary
        case .finalizeCommit: return try await runLinkCleanup(.commit, link: link, custody: custody)
        case .finalizeDuplicate: return try await runLinkCleanup(.duplicate, link: link, custody: custody)
        case .cancel: return try await runLinkCleanup(.cancel, link: link, custody: custody)
        case .verify: ready = try await verifyLink(link, custody: custody)
        case .install: ready = link
        case .unsupported: throw ServiceFailure.unsupportedOperation
        }
        try await validateLinkRetirement(ready, custody: custody)
        if let existing = duplicateAccount(ready) {
            return try await resolveDuplicate(ready, existing: existing, custody: custody)
        }
        return try await installLink(ready, custody: custody)
    }

    private func verifyLink(
        _ original: AccountLinkRecord,
        custody: any AccountLinkCustody
    ) async throws -> AccountLinkRecord {
        var link = original
        let identity = try await custody.verify(link)
        try checkLinkActive()
        guard identity.selfID.rawValue.utf8.count <= 512, identity.label.utf8.count <= 512 else {
            throw ServiceFailure.frameTooLarge
        }
        if let target = link.targetAccountID {
            if let record = records[target] {
                try checkLinkAuthentication(record)
            }
            // An account signs back in only as itself.
            guard records[target]?.selfID == identity.selfID
            else { throw ServiceFailure.wrongIdentity }
        }
        link.selfID = identity.selfID
        link.label = identity.label
        link.phase = "verified"
        try saveLink(link)
        return link
    }

    private func installLink(
        _ link: AccountLinkRecord,
        custody: any AccountLinkCustody
    ) async throws -> AccountLinkSummary {
        guard !changing.contains(link.accountID) else { throw ServiceFailure.overloaded }
        changing.insert(link.accountID)
        defer { finishChange(link.accountID) }
        try checkLinkActive()
        let account = try linkedAccount(link)
        if let runtime = runtimes[link.accountID] {
            await runtime.stop()
            runtimes[link.accountID] = nil
        }
        do {
            return try await applyLinkInstallation(link, account: account, custody: custody)
        } catch {
            if let current = records[link.accountID] {
                try? await startLinkedAccount(current)
            }
            throw error
        }
    }

    private func applyLinkInstallation(
        _ original: AccountLinkRecord, account: AccountRecord, custody: any AccountLinkCustody
    ) async throws -> AccountLinkSummary {
        var link = original
        for step in try AccountLinkFlow.installation() {
            switch step {
            case .checkActive: try checkLinkActive()
            case .saveInstalling: try setLinkPhase("installing", link: &link)
            case .installCredentials: try await custody.install(link)
            case .validateRetirement: try await validateLinkRetirement(link, custody: custody)
            case .resolveDuplicate:
                if let existing = duplicateAccount(link) {
                    return try await resolveDuplicate(link, existing: existing, custody: custody)
                }
            case .commitBinding: try commitBinding(account, link: &link)
            case .startRuntime: try await startLinkedAccount(account)
            }
        }
        return try await runLinkCleanup(.commit, link: link, custody: custody)
    }

    private func commitBinding(_ account: AccountRecord, link: inout AccountLinkRecord) throws {
        guard let registry = registry as? any AccountLinkRegistry
        else { throw ServiceFailure.unsupportedOperation }
        try registry.commitLink(link, account: account)
        records[account.id] = account
        link.phase = "committed"
        links[link.id] = link
        accountStateChanged()
    }

    private func duplicateAccount(_ link: AccountLinkRecord) -> ConnectedAccountID? {
        guard link.targetAccountID == nil else { return nil }
        return records.values.first { $0.principalID == link.principalID && $0.selfID == link.selfID }?.id
    }

    private func resolveDuplicate(
        _ link: AccountLinkRecord, existing: ConnectedAccountID, custody: any AccountLinkCustody
    ) async throws -> AccountLinkSummary {
        var duplicate = link
        duplicate.resolvedAccountID = existing
        duplicate.phase = "duplicate"
        try saveLink(duplicate)
        return try await runLinkCleanup(.duplicate, link: duplicate, custody: custody)
    }

    private func linkedAccount(_ link: AccountLinkRecord) throws -> AccountRecord {
        guard let identity = link.selfID else { throw ServiceFailure.invalidRequest }
        if let target = link.targetAccountID {
            guard var current = records[target], !current.isRemoving,
                  current.credentialGeneration == link.previousGeneration,
                  current.selfID == identity else { throw ServiceFailure.revisionConflict }
            try checkLinkAuthentication(current)
            current.authenticationState = nil
            current.credentialGeneration = link.generation
            current.revision = ServiceAccountRevision(UUID().uuidString)
            return current
        }
        guard !records.values
            .contains(where: { $0.principalID == link.principalID && $0.selfID == identity }) else {
            throw ServiceFailure.operationConflict
        }
        return AccountRecord(
            id: link.accountID,
            principalID: link.principalID,
            selfID: identity,
            label: link.label,
            credentialGeneration: link.generation,
            position: nextAccountPosition()
        )
    }

    private func startLinkedAccount(_ account: AccountRecord) async throws {
        guard account.isEnabled, account.authenticationState == nil, runtimes[account.id] == nil,
              !shuttingDown else { return }
        let runtime = try makeRuntime(account)
        runtimes[account.id] = runtime
        await runtime.start()
    }

    private func runLinkCleanup(
        _ action: AccountLinkFlow.Cleanup, link: AccountLinkRecord, custody: any AccountLinkCustody
    ) async throws -> AccountLinkSummary {
        var current = link
        for step in try AccountLinkFlow.cleanup(action, hasPrevious: link.previousGeneration != nil) {
            switch step {
            case .saveCanceling: try setLinkPhase("canceling", link: &current)
            case .discardStaging: try await custody.discardStaging(current)
            case .eraseCandidate:
                try await custody.eraseGeneration(account: link.accountID, generation: link.generation)
            case .erasePrevious:
                guard let previous = link.previousGeneration else { throw ServiceFailure.internalFailure }
                try await custody.eraseGeneration(account: link.accountID, generation: previous)
            case .saveCanceled: try setLinkPhase("canceled", link: &current)
            case .saveCompleted: try setLinkPhase("completed", link: &current)
            case .saveAlreadyConnected: try setLinkPhase("alreadyConnected", link: &current)
            }
        }
        return current.summary
    }

    private func setLinkPhase(_ phase: String, link: inout AccountLinkRecord) throws {
        link.phase = phase
        try saveLink(link)
    }

    private func validateLinkRetirement(
        _ link: AccountLinkRecord,
        custody: any AccountLinkCustody
    ) async throws {
        guard let registry = registry as? any AccountLinkRegistry
        else { throw ServiceFailure.unsupportedOperation }
        do {
            try registry.validateLinkAdmission(link)
        } catch let failure as ServiceFailure where failure == .staleAccount {
            _ = try await runLinkCleanup(.cancel, link: link, custody: custody)
            throw failure
        }
    }

    func finishLinksForRemoval(_ record: AccountRecord) async throws {
        let related = links.values.filter {
            $0.principalID == record.principalID &&
                ($0.accountID == record.id || $0.targetAccountID == record.id || $0
                    .resolvedAccountID == record.id || $0.selfID == record.selfID)
        }
        for link in related {
            if let work = linkTasks[link.id] {
                work.cancel(); _ = await work.result
            }
            guard let current = links[link.id], !AccountLinkFlow.isTerminal(current) else { continue }
            _ = try await runLink(current.id, cancel: true)
        }
    }

    private func checkLinkAuthentication(_ record: AccountRecord) throws {
        switch record.authenticationState {
        case nil, "required": return
        case "erasing": throw ServiceFailure.accountCleanupPending
        default: throw ServiceFailure.unsupportedOperation
        }
    }

    private func checkLinkActive() throws {
        try Task.checkCancellation()
        guard !shuttingDown else { throw ServiceFailure.overloaded }
    }
}
