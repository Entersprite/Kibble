import ChatAPI
import ChatKit
import Foundation
import LocalBridgeBackend

/// One platform media driver for the Rust device lease. It receives no client
/// requests and never decides which client owns a call.
@MainActor
final class NativeCallPump {
    private final class Active {
        let ticket: UUID
        let account: ConnectedAccountID
        let call: UUID
        var source: LocalBridgeAudioCallService?
        var binding: NativeAccountCallBinding?
        var events: Task<Void, Never>?
        var join: Task<Void, Never>?
        var control: Task<Void, Never>?
        var closing: Task<Void, Never>?

        init(ticket: UUID, account: ConnectedAccountID, call: UUID) {
            self.ticket = ticket
            self.account = account
            self.call = call
        }
    }

    private let endpoint: NativeServiceEndpoint
    private let custody: LocalAccountCustody
    private let bindings: NativeAccountCallBindings
    private let device: NativeCallDevice
    private var worker: Task<Void, Never>?
    private var active: Active?

    init(
        endpoint: NativeServiceEndpoint, custody: LocalAccountCustody,
        bindings: NativeAccountCallBindings, device: NativeCallDevice
    ) {
        self.endpoint = endpoint
        self.custody = custody
        self.bindings = bindings
        self.device = device
    }

    func start() async throws {
        let wakeups = try await endpoint.registerCallDriver(device)
        worker = Task { [weak self] in
            for await _ in wakeups {
                guard let self, !Task.isCancelled else { return }
                await drain()
            }
        }
    }

    func stop() async {
        worker?.cancel()
        await worker?.value
        worker = nil
        if let active {
            await close(active, failed: false)
        }
        await endpoint.unregisterCallDriver(device)
    }

    private func drain() async {
        while !Task.isCancelled {
            do {
                guard let work = try await endpoint.nextCallWork(device) else { return }
                await dispatch(work)
            } catch let failure as ServiceFailure where failure == .overloaded {
                try? await Task.sleep(for: .milliseconds(5))
            } catch { return }
        }
    }

    private func dispatch(_ work: NativeCallWork) async {
        switch work.kind {
        case .join:
            guard active == nil, let account = work.account, let call = work.callID else {
                await report(.init(ticket: work.ticket, kind: .closed, failed: true))
                return
            }
            let entry = Active(ticket: work.ticket, account: account, call: call)
            active = entry
            entry.join = Task { [weak self, weak entry] in
                guard let self, let entry else { return }
                await join(work, entry: entry)
            }
        case .mute, .interaction:
            guard let entry = active, entry.ticket == work.ticket, entry.closing == nil,
                  let source = entry.source else {
                await report(.init(
                    ticket: work.ticket,
                    kind: .outcome,
                    command: work.command,
                    accepted: false
                ))
                return
            }
            entry.control = Task { [weak self] in
                let accepted: Bool
                do {
                    try await Self.perform(work, source: source, callID: entry.call)
                    accepted = true
                } catch {
                    accepted = false
                }
                await self?.report(.init(
                    ticket: work.ticket,
                    kind: .outcome,
                    command: work.command,
                    accepted: accepted
                ))
            }
        case .stop:
            if let active, active.ticket == work.ticket {
                await close(active, failed: false)
            } else {
                await report(.init(ticket: work.ticket, kind: .closed, failed: false))
            }
        }
    }

    private static func perform(
        _ work: NativeCallWork, source: LocalBridgeAudioCallService, callID: UUID
    ) async throws {
        if work.kind == .mute, let muted = work.muted {
            try await source.setMuted(muted, callID: callID)
            return
        }
        guard let action = work.action else { throw ServiceFailure.invalidRequest }
        switch action.kind {
        case .hand:
            guard let raised = action.raised else { throw ServiceFailure.invalidRequest }
            try await source.setHandRaised(raised, callID: callID)
        case .invite:
            guard let memberID = action.memberID else { throw ServiceFailure.invalidRequest }
            try await source.inviteHostedToCall(memberID, callID: callID, requestID: work.command)
        case .activity:
            guard let activity = action.activity else { throw ServiceFailure.invalidRequest }
            try await source.performCallActivity(activity, callID: callID)
        }
    }

    private func join(_ work: NativeCallWork, entry: Active) async {
        do {
            guard let revision = work.revision, let identity = work.selfID,
                  let generation = work.credentialGeneration else {
                throw ServiceFailure.invalidRequest
            }
            let store = try await custody.credentialStore(
                account: entry.account, generation: generation, expectedIdentity: identity
            )
            guard let summary = try await store.summary(at: .now)
            else { throw ServiceFailure.authenticationRequired }
            try check(entry)
            let binding = bindings.hostedBinding(account: entry.account, revision: revision)
            let trial = MeetDMCallTrial(store: store, expectedSession: summary, proof: .native)
            let source = LocalBridgeAudioCallService(trial: trial, mediaFactory: { binding.makeMedia() })
            entry.source = source
            entry.binding = binding
            await binding.install(source)
            try check(entry)
            entry.events = Task { [weak self, weak entry] in
                for await event in source.events {
                    guard let self, let entry, !Task.isCancelled else { return }
                    await observe(event, entry: entry)
                }
            }
            try await connect(work, entry: entry, source: source)
            try check(entry)
            await report(.init(ticket: work.ticket, kind: .outcome, command: work.command, accepted: true))
        } catch {
            guard entry.closing == nil else { return }
            scheduleClose(entry, failed: true)
        }
    }

    private func connect(
        _ work: NativeCallWork,
        entry: Active,
        source: LocalBridgeAudioCallService
    ) async throws {
        guard let url = work.url, let media = work.media, let resolution = work.resolution else {
            throw ServiceFailure.invalidRequest
        }
        let signaling: HostedMeetRPC = { [endpoint, device, ticket = entry.ticket] request, body in
            try await endpoint.callSignaling(request, body: body, device: device, ticket: ticket)
        }
        if let direct = work.direct {
            var beforeRing: (@MainActor @Sendable () async throws -> Void)?
            if direct.ring {
                beforeRing = {
                    try self.check(entry)
                    try await self.endpoint.reportCallWork(
                        .init(ticket: entry.ticket, kind: .audioReady), device: self.device
                    )
                }
            }
            try await source.joinHostedDirect(
                at: url, callID: entry.call, direct: .init(
                    recipient: direct.recipient,
                    beforeRing: beforeRing, incoming: direct.incoming == true
                ),
                resolution: resolution, signaling: signaling
            )
        } else {
            try await source.joinHostedMeeting(
                at: url, callID: entry.call, media: media, resolution: resolution,
                conversation: work.conversation, signaling: signaling
            )
        }
    }

    private func check(_ entry: Active) throws {
        try Task.checkCancellation()
        guard active === entry, entry.closing == nil else { throw CancellationError() }
    }

    private func observe(_ event: AudioCallEvent, entry: Active) async {
        guard active === entry, entry.closing == nil else { return }
        let update: NativeCallReport
        switch event {
        case let .participantsChanged(id, participants):
            update = .init(ticket: entry.ticket, kind: .participants, callID: id, participants: participants)
        case let .interactionChanged(id, interaction):
            update = .init(ticket: entry.ticket, kind: .interaction, callID: id, interaction: interaction)
        case let .snapshot(call):
            update = .init(
                ticket: entry.ticket, kind: .progress, phase: call.phase, muted: call.isMuted,
                remoteMuted: call.remoteMuted, callID: call.id
            )
        case let .meetingSnapshot(call), let .conversationSnapshot(call):
            update = .init(
                ticket: entry.ticket, kind: .progress, phase: call.phase, muted: call.isMuted,
                admission: call.admission, title: call.target.displayName, callID: call.id
            )
        default:
            return
        }
        guard update.callID == entry.call else { return }
        if let phase = update.phase, phase.isTerminal {
            scheduleClose(entry, failed: phase == .failed)
        } else {
            await report(update)
        }
    }

    private func scheduleClose(_ entry: Active, failed: Bool) {
        Task { [weak self, weak entry] in
            guard let self, let entry else { return }
            await close(entry, failed: failed)
        }
    }

    private func close(_ entry: Active, failed: Bool) async {
        if let closing = entry.closing {
            await closing.value; return
        }
        let task = Task {
            entry.join?.cancel()
            entry.control?.cancel()
            entry.events?.cancel()
            await entry.source?.stop()
            await entry.join?.value
            await entry.control?.value
            await entry.events?.value
            await entry.binding?.retireMedia()
            if active === entry {
                active = nil
            }
            await report(.init(ticket: entry.ticket, kind: .closed, failed: failed))
        }
        entry.closing = task
        await task.value
    }

    private func report(_ report: NativeCallReport) async {
        try? await endpoint.reportCallWork(report, device: device)
    }
}
