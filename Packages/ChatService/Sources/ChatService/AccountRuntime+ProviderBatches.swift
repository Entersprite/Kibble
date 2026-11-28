import ChatAPI
import ChatKit
import ChatRules
import Foundation

extension AccountRuntime {
    func consumeProviderBatches(
        from source: any ProviderCheckpointBackend, epoch: RuntimeEpoch
    ) async {
        for await batch in source.providerEventBatches {
            guard isCurrent(epoch) else { return }
            await ingestProviderBatch(batch, from: source, epoch: epoch)
        }
    }

    private func ingestProviderBatch(
        _ batch: ProviderEventBatch, from source: any ProviderCheckpointBackend, epoch: RuntimeEpoch
    ) async {
        guard let storage = storage as? any ServiceProviderCheckpointStorage else {
            await quarantine(.storage); return
        }
        do {
            try ProviderBatchBounds.validateIngress(batch)
            let baseline = batch.directoryReadBegan ? try storage.conversations() : nil
            let events = try mergedProviderEvents(batch)
            let trusted = events.allSatisfy {
                RuntimeLifecycle.acceptsProviderEvent($0, accountMember: record.selfID)
            }
            guard trusted else {
                await quarantine(.authentication); return
            }
            for event in events {
                invalidateQueries(for: event)
                invalidateCallFacts(for: event)
            }
            let page = try storage.appendProviderBatch(batch, canonicalEvents: events)
            for item in page.events {
                providerEventCommitted(item.event)
            }
            providerDirectoryCommitted(batch, baseline: baseline)
            if !page.events.isEmpty {
                try publish(page)
            }
            await source.acknowledgeProviderBatch(batch.id)
            guard acceptsRuntimeEpoch(epoch) else { return }
            for item in page.events {
                await scheduleEffects(for: item.event)
            }
            if page.events.contains(where: { Self.changesProviderConnection($0.event) }) {
                await publishProviderStatus()
            }
        } catch { await quarantine(.storage) }
    }

    private func providerDirectoryCommitted(_ batch: ProviderEventBatch, baseline: [Conversation]?) {
        if let baseline {
            reads.providerDirectoryBaseline = baseline
        }
        if batch.directory != nil {
            reads.providerDirectoryBaseline = nil
            reads.directoryCompletedAt = now()
        }
    }

    private func mergedProviderEvents(_ batch: ProviderEventBatch) throws -> [ChatEvent] {
        var events = batch.events
        if batch.invalidatesHistory {
            events.insert(.historyInvalidated, at: 0)
        }
        if let snapshot = batch.directory {
            let current = try storage.conversations()
            let merged = snapshot.merging(
                current: current,
                baseline: reads.providerDirectoryBaseline ?? current
            )
            if Set(merged) != Set(current) {
                events.insert(.conversationsChanged(merged), at: 0)
            }
        }
        return events
    }

    private static func changesProviderConnection(_ event: ChatEvent) -> Bool {
        if case .connectionStateChanged = event {
            return true
        }
        return false
    }

    private func providerEventCommitted(_ event: ChatEvent) {
        callDirectoryChanged(by: event)
        invalidateMediaQueries(for: event)
        if ServiceReducer.hasEffects(for: event) {
            notificationsChanged()
        }
        if case let .connectionStateChanged(state) = event {
            setProviderConnection(state)
        }
        if case let .resourceSyncChanged(status) = event {
            resourceSyncCommitted(status)
        }
    }
}
