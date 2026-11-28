import ChatAPI
import ChatKit
import Foundation

extension AccountRuntime {
    func dispatchClientAttachment(
        _ request: ServiceRequest,
        context: ServiceSessionContext
    ) throws -> JSONValue {
        let key = ClientInterestKey(context)
        let now = ContinuousClock.now
        expireClientInterests(at: now)
        switch request.operation {
        case AttachAccountClient.operation:
            return try attachClient(request, key: key, now: now)
        case DetachAccountClient.operation:
            let payload = try request.decodePayload(DetachAccountClient.self)
            if let lease = clientInterests[key]?.lease, lease.id == payload.attachmentID {
                clientInterests[key]?.lease = nil
                clientInterests[key]?.retainedUntil = now + ClientInterestCore.fence
                subscriptions.closeAttachment(lease.identity)
                clientInterestsChanged()
            }
            return try ServiceCodec.value(ServiceUnit())
        default: throw ServiceFailure.unsupportedOperation
        }
    }

    private func attachClient(
        _ request: ServiceRequest, key: ClientInterestKey, now: ContinuousClock.Instant
    ) throws -> JSONValue {
        guard ClientInterestCore.nextRevision(interestRevision) != nil else {
            clientInterestsChanged(); throw ServiceFailure.overloaded
        }
        let payload = try request.decodePayload(AttachAccountClient.self)
        let generation = try ClientInterestCore.stamp(payload.generation, deadline: request.header.deadline)
        let current = clientInterests[key]
        let plan = try ClientInterestCore.attach(
            generation, existing: current, retained: clientInterests.count,
            leased: clientInterests.values.count(where: { $0.lease != nil })
        )
        let expires = now + ClientInterestCore.lease
        let retainedUntil = now + ClientInterestCore.fence
        switch plan {
        case .renew:
            guard var lease = current?.lease else { throw ServiceFailure.internalFailure }
            lease.expires = expires
            clientInterests[key]?.lease = lease
            clientInterests[key]?.retainedUntil = retainedUntil
            return try attachmentValue(lease.id)
        case .replace:
            guard let previous = current?.lease else { throw ServiceFailure.internalFailure }
            subscriptions.closeAttachment(previous.identity)
        case .install: break
        }
        let lease = ClientInterestLease(expires: expires)
        clientInterests[key] = ClientInterestSlot(
            generation: generation, retainedUntil: retainedUntil, lease: lease
        )
        clientInterestsChanged()
        startInterestSweep()
        return try attachmentValue(lease.id)
    }

    func validateAttachment(
        _ id: ClientAttachmentID?, context: ServiceSessionContext
    ) throws -> (key: ClientInterestKey, identity: UUID) {
        let key = ClientInterestKey(context)
        guard let id, let lease = clientInterests[key]?.lease,
              lease.id == id, lease.expires > .now else { throw ServiceFailure.clientAttachmentExpired }
        return (key, lease.identity)
    }

    func expireClientInterests(at now: ContinuousClock.Instant) {
        var changed = false
        for (key, var slot) in clientInterests {
            let expiry = ClientInterestCore.expiry(slot, at: now)
            if var lease = slot.lease {
                if expiry.retireLease {
                    slot.lease = nil
                    subscriptions.closeAttachment(lease.identity)
                    changed = true
                } else {
                    let before = lease.typing.count
                    lease.typing = lease.typing.filter {
                        $0.value > now && (try? authorizePrivacy($0.key.command(active: true))) != nil
                    }
                    changed = changed || before != lease.typing.count
                    lease.hints = lease.hints.filter { $0.value.retainUntil > now }
                    slot.lease = lease
                }
            }
            clientInterests[key] = expiry.forgetSession ? nil : slot
        }
        if changed {
            clientInterestsChanged()
        }
    }

    private func attachmentValue(_ id: ClientAttachmentID) throws -> JSONValue {
        let expires = Date().addingTimeInterval(ClientInterestCore.leaseSeconds)
        return try ServiceCodec.value(ClientAttachment(id: id, expiresAt: expires))
    }

    private func startInterestSweep() {
        guard interestSweep == nil else { return }
        interestSweep = Task { [weak self] in
            while !Task.isCancelled {
                do { try await Task.sleep(for: .seconds(1)) } catch { return }
                guard await self?.sweepInterestTick() == true else { return }
            }
        }
    }

    private func sweepInterestTick() -> Bool {
        expireClientInterests(at: .now)
        if clientInterests.isEmpty {
            interestSweep = nil; return false
        }
        return true
    }
}
