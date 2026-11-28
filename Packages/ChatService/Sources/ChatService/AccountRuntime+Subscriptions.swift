import ChatAPI
import ChatKit
import Foundation

extension AccountRuntime {
    func subscribe(
        after cursor: ServiceCursor?, attachment: ClientAttachmentID?, context: ServiceSessionContext
    ) throws -> AsyncThrowingStream<Data, any Error> {
        try requireRuntimeAccess(transport: true)
        let plan = try subscriptions.openPlan()
        let identity = try attachment.map { try validateAttachment($0, context: context).identity }
        let (stream, continuation) = AsyncThrowingStream<Data, any Error>
            .makeStream(bufferingPolicy: .bufferingOldest(plan.buffer))
        let page = try storage.readEvents(
            after: cursor,
            limit: plan.replayLimit,
            includingHistory: snapshotHistory(for: context)
        )
        let bytes = try ServiceEventPageEncoding.encode(page)
        let handle = try subscriptions.register(continuation, attachment: identity)
        continuation.yield(bytes)
        if page.snapshot != nil {
            requestBackfill(replay: true)
        }
        continuation.onTermination = { [weak self] _ in
            Task { await self?.unsubscribe(handle) }
        }
        return stream
    }

    func snapshotHistory(for context: ServiceSessionContext?) -> Set<Conversation.ID> {
        guard let context, let lease = clientInterests[ClientInterestKey(context)]?.lease,
              lease.expires > .now else { return [] }
        return lease.conversations
    }

    private func unsubscribe(_ handle: SubscriptionHandle) {
        subscriptions.unsubscribe(handle)
    }

    func publish(_ page: ServiceEventPage) throws {
        let bytes = try ServiceEventPageEncoding.encode(page)
        subscriptions.publish(bytes)
    }
}
