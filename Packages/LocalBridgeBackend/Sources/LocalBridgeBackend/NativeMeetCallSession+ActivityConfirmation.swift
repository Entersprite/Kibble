import ChatKit
import Foundation
import GChatBridgeCore

extension NativeMeetCallSession {
    func confirmActivityWrite(_ activity: CallActivity, baseline: Set<UUID>, fields: [Int]) async throws {
        if fields.isEmpty {
            _ = try await readActivityState(requiring: [])
            try confirmActivity(activity, baseline: baseline)
            return
        }

        // Meet can acknowledge a write before the new state is published.
        // Retry only the readback, within one deadline for both waits and reads.
        let deadline = ContinuousClock.now + .seconds(5)
        while ContinuousClock.now < deadline {
            let remaining = ContinuousClock.now.duration(to: deadline)
            if try await readActivityState(requiring: fields, timeout: remaining) != nil,
               (try? confirmActivity(activity, baseline: baseline)) != nil {
                return
            }
            let pause = min(.milliseconds(400), ContinuousClock.now.duration(to: deadline))
            if pause > .zero {
                try await Task.sleep(for: pause)
            }
        }
        throw ChatError.transport("The meeting activity could not be confirmed.")
    }

    func confirmActivity(_ activity: CallActivity, baseline: Set<UUID>) throws {
        typealias Report = MeetActivityObservations.Observation
        let confirmed: Bool
        switch activity.action {
        case "recording", "transcription", "notes":
            let phases: [String: UInt64] = ["starting": 1, "active": 2, "stopped": 3]
            let artifact = activities.artifacts.first { $0.kind == activity.action }
            let reports = artifact.map {
                [Report(text: $0.recordingCaptionLanguage, state: phases[$0.phase])]
            } ?? []
            confirmed = MeetActivityObservations.confirms(
                .artifact, enabled: activity.enabled, text: activity.recordingCaptionLanguage,
                observations: reports
            )
        case "attendance":
            confirmed = MeetActivityObservations.confirms(
                .attendance, enabled: activity.enabled,
                observations: [Report(flag: activities.attendanceReportEnabled)]
            )
        case "createPoll":
            let reports = activities.polls.map {
                Report(text: $0.question, values: $0.options, existed: baseline.contains($0.id))
            }
            confirmed = MeetActivityObservations.confirms(
                .createPoll, enabled: activity.enabled, text: activity.text, values: activity.options,
                observations: reports
            )
        case "askQuestion":
            let reports = activities.questions
                .map { Report(text: $0.text, existed: baseline.contains($0.id)) }
            confirmed = MeetActivityObservations.confirms(
                .askQuestion, enabled: activity.enabled, text: activity.text, observations: reports
            )
        default:
            confirmed = confirmAddressedActivity(activity, baseline: baseline)
        }
        guard confirmed else { throw ChatError.transport("The meeting activity could not be confirmed.") }
    }

    private func confirmAddressedActivity(_ activity: CallActivity, baseline: Set<UUID>) -> Bool {
        typealias Report = MeetActivityObservations.Observation
        typealias Rule = MeetActivityObservations.Confirmation
        let address = activity.resourceID
        let rule: Rule
        let values: [String]
        let reports: [Report]
        switch activity.action {
        case "sharePollResults":
            rule = .sharePollResults
            values = []
            reports = activities.polls.map { Report(flag: $0.resultsVisible, addressed: $0.id == address) }
        case "closePoll":
            rule = .closePoll
            values = []
            reports = activities.polls.map { Report(flag: $0.isOpen, addressed: $0.id == address) }
        case "votePoll":
            rule = .votePoll
            values = activity.selections.map(String.init)
            reports = activities.polls.map { Report(
                values: $0.selections.map(String.init),
                addressed: $0.id == address
            ) }
        case "answerQuestion", "voteQuestion":
            let answer = activity.action == "answerQuestion"
            rule = answer ? .answerQuestion : .voteQuestion
            values = []
            reports = activities.questions.map {
                Report(flag: answer ? $0.isAnswered : $0.hasVoted, addressed: $0.id == address)
            }
        case "createRooms", "createAndOpenRooms", "openRooms", "closeRooms", "assignRoom":
            return confirmRoomActivity(activity, baseline: baseline)
        default:
            return false
        }
        return MeetActivityObservations.confirms(
            rule,
            enabled: activity.enabled,
            values: values,
            observations: reports
        )
    }

    private func confirmRoomActivity(_ activity: CallActivity, baseline: Set<UUID>) -> Bool {
        typealias Report = MeetActivityObservations.Observation
        switch activity.action {
        case "createRooms", "createAndOpenRooms":
            let reports = activities.rooms.map {
                Report(text: $0.name, flag: $0.isOpen, existed: baseline.contains($0.id))
            }
            return MeetActivityObservations.confirms(
                .createRooms, enabled: activity.enabled, values: activity.options, observations: reports
            )
        case "openRooms", "closeRooms":
            return MeetActivityObservations.confirms(
                .openRooms, enabled: activity.action == "openRooms",
                observations: activities.rooms.map { Report(flag: $0.isOpen) }
            )
        case "assignRoom":
            let reports = activities.rooms.map {
                Report(values: $0.participants.map(\.uuidString), addressed: $0.id == activity.resourceID)
            }
            return MeetActivityObservations.confirms(
                .assignRoom, enabled: activity.enabled, values: activity.participantIDs.map(\.uuidString),
                observations: reports
            )
        default:
            return false
        }
    }
}
