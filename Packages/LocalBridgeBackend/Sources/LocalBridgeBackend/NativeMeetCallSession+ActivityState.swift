import ChatKit
import Foundation
import GChatBridgeCore

extension NativeMeetCallSession {
    func prepareActivityWrite(_ activity: CallActivity) async throws
        -> (fields: [Int], snapshot: MeetActivityCollections.Snapshot) {
        let fields: [Int] = switch activity.action {
        case "createPoll", "votePoll", "closePoll", "sharePollResults": [4, 5]
        case "askQuestion", "voteQuestion", "answerQuestion": [6, 7]
        case "createRooms", "createAndOpenRooms", "openRooms", "closeRooms": [8]
        case "assignRoom": [8, 9]
        default: []
        }
        guard let snapshot = try await readActivityState(requiring: fields) else {
            throw MeetCallWire.WireError.malformedResponse
        }
        guard activities.availableActions.contains(activity.action) else {
            throw ChatError.unsupported(capability: "meetingActivity")
        }
        return (fields, snapshot)
    }

    func readActivityState(requiring fields: [Int], timeout: Duration? = nil) async throws
        -> MeetActivityCollections.Snapshot? {
        let snapshot = try await device.activityCollections(
            isolatingOptionalFailures: !fields.isEmpty,
            timeout: timeout
        )
        try await check()
        await reconcileActivities(snapshot)
        try await check()
        // The addressed collections require current full data on both reads.
        let confirmed = fields.allSatisfy { field in
            guard let version = snapshot.versions[field] else { return false }
            return version == activityVersions[field]
        }
        return confirmed ? snapshot : nil
    }

    func reconcileActivities(_ snapshot: MeetActivityCollections.Snapshot) async {
        let messageDevice = snapshot.messages == nil ? nil : await device.localDeviceName
        guard !closed else { return }
        // Never apply an older full collection after a newer mutation read-back.
        let accepted = snapshot.versions.filter {
            MeetActivityObservations.acceptsVersion($0.value, after: activityVersions[$0.key])
        }
        updateActivityCollectionFailures(snapshot.unavailableFields, confirmed: Set(accepted.keys))
        let previousPermissions = localCapturePermissions
        reconcileHostControls(snapshot)
        for (key, version) in accepted {
            activityVersions[key] = version
        }
        if accepted[1] != nil, let space = snapshot.space {
            reconcileMeetingSpace(space)
        }
        if accepted[3] != nil, let messages = snapshot.messages {
            reconcileActivityMessages(messages, local: messageDevice)
        }
        if accepted[5] != nil, let series = snapshot.pollSeries {
            let row = series.first.map(MeetActivityObservations.series)
            pollsAccepting = row?.accepting ?? false
            pollSeries = row?.name
        }
        if accepted[7] != nil, let series = snapshot.questionSeries {
            let row = series.first.map(MeetActivityObservations.series)
            activities.allowsAnonymousQuestions = row?.anonymous
            questionsAccepting = row?.accepting ?? false
            questionSeries = row?.name
        }
        if accepted[4] != nil, let polls = snapshot.polls {
            reconcilePolls(polls)
        }
        if accepted[6] != nil, let questions = snapshot.questions {
            reconcileQuestions(questions)
        }
        if accepted[8] != nil, let breakout = snapshot.breakout {
            reconcileRooms(breakout)
        }
        if accepted[9] != nil, let people = snapshot.users {
            reconcileRoomPeople(people)
        }
        pruneActivityResources()
        updateActivityAvailability()
        await publishActivityState(previousPermissions: previousPermissions)
    }

    private func publishActivityState(previousPermissions: LocalCapturePermissions) async {
        let permissions = localCapturePermissions
        activities.microphoneRestricted = permissions.microphone ? nil : true
        if !permissions.microphone {
            if previousPermissions.microphone {
                hostControls.microphoneInterruptionVersion += 1
            }
            desiredMuted = true
        }
        if permissions.microphone != previousPermissions.microphone
            || permissions.camera != previousPermissions.camera {
            lines.append("Native capture: microphone=\(permissions.microphone) camera=\(permissions.camera)")
            await media.setCaptureAllowed(microphone: permissions.microphone, camera: permissions.camera)
        }
        if previousPermissions.screen != localCapturePermissions.screen {
            await media.setScreenSharingAllowed(localCapturePermissions.screen)
        }
        guard !closed else { return }
        await receiveActivities?(activities)
    }

    private func pruneActivityResources() {
        let ids = Set(activities.messages.map(\.id) + (activities.waitingRoomMessages ?? []).map(\.id)
            + activities.polls.map(\.id)
            + activities.questions.map(\.id) + activities.rooms.map(\.id) + activities.people.map(\.id))
        activityResources = activityResources.filter { ids.contains($0.key) }
    }

    private func reconcileMeetingSpace(_ space: Data) {
        let facts = MeetActivityObservations.space(space)
        if !facts.artifacts.isEmpty {
            activities.artifacts = facts.artifacts.map { artifact in
                artifactSessions[artifact.kind] = artifact.session
                return CallArtifact(
                    kind: artifact.kind, phase: artifact.phase,
                    recordingCaptionLanguage: artifact.language, issue: artifact.issue
                )
            }
        }
        if let attendance = facts.attendance, let locked = facts.chatLocked {
            activities.attendanceReportEnabled = attendance
            activityChatLocked = locked
        }
    }

    private func reconcileActivityMessages(_ messages: [Data], local: String?) {
        mergeActivityMessages(messages, replacing: true, local: local)
        if canMessageWaitingRoom {
            mergeWaitingRoomMessages(messages, replacing: true)
        }
    }

    func mergeActivityMessages(_ values: [Data], replacing: Bool, local: String?) {
        var messages = replacing ? [] : activities.messages
        for value in values.prefix(256) {
            guard let observation = MeetActivityObservations.publicMessage(value) else { continue }
            let id = activityHandle(observation.name, kind: "message")
            if let sentAt = observation.sentAt {
                meetingMessageTimes[id] = sentAt
            }
            let device = observation.device
            let sender = device.flatMap { participantDevices[$0]?.displayName } ?? "Participant"
            let pinned = observation.pinned
            let canChangePin = pinned.map {
                Self.canChangeMeetingMessagePin(
                    sender: device,
                    local: local,
                    pinned: $0,
                    role: hostControls.access?.role
                )
            }
            let message = CallMeetingMessage(
                id: id,
                sender: sender,
                text: observation.text,
                isPinned: pinned,
                canChangePin: canChangePin == true ? true : nil
            )
            if let index = messages.firstIndex(where: { $0.id == id }) {
                messages[index] = message
            } else {
                messages.append(message)
            }
        }
        // Full reads and channel receipts can arrive in different orders.
        let sorted = messages.sorted {
            (meetingMessageTimes[$0.id] ?? .distantPast) < (meetingMessageTimes[$1.id] ?? .distantPast)
        }
        activities.messages = Array(sorted.suffix(256))
        let messageIDs = Set(activities.messages.map(\.id))
        meetingMessageTimes = meetingMessageTimes.filter { messageIDs.contains($0.key) }
        activityResources = activityResources
            .filter { $0.value.kind != "message" || messageIDs.contains($0.key) }
    }

    func reconcilePolls(_ values: [Data]) {
        currentActivityPolls = [:]
        activities.polls = values.compactMap { value in
            guard let row = MeetActivityObservations.poll(value, parent: pollSeries) else { return nil }
            let id = activityHandle(row.name, kind: "poll")
            currentActivityPolls[id] = value
            return CallPoll(
                id: id, question: row.question, options: row.options.map(\.label),
                votes: row.options.map(\.votes),
                selections: row.options.indices.filter { row.options[$0].selected },
                isOpen: row.open, resultsVisible: row.visible
            )
        }
    }

    func reconcileQuestions(_ values: [Data]) {
        currentActivityQuestions = [:]
        activities.questions = values.compactMap { value in
            guard let row = MeetActivityObservations.question(value, parent: questionSeries)
            else { return nil }
            let id = activityHandle(row.name, kind: "question")
            currentActivityQuestions[id] = value
            return CallQuestion(
                id: id,
                text: row.text,
                votes: row.votes,
                hasVoted: row.voted,
                isAnswered: row.answered
            )
        }
    }

    func reconcileRoomPeople(_ people: [Data]) {
        roomAssignments = [:]
        activities.people = people.compactMap { person in
            guard let row = MeetActivityObservations.person(person) else { return nil }
            let id = activityHandle(row.name, kind: "person")
            if let room = row.assignedRoom {
                roomAssignments[room, default: []].append(id)
            }
            return CallBreakoutPerson(id: id, name: row.title ?? "Participant")
        }
        applyRoomAssignments()
    }

    func applyRoomAssignments() {
        for index in activities.rooms.indices {
            guard let name = activityResources[activities.rooms[index].id]?.name else { continue }
            activities.rooms[index].participants = roomAssignments[name] ?? []
        }
    }

    func reconcileRooms(_ value: Data) {
        let facts = MeetActivityObservations.rooms(value)
        breakoutInitialized = facts.status != 0
        activities.breakoutClosing = facts.status == MeetActivityWire.BreakoutStatus.closing
            .rawValue ? true : nil
        activities.breakoutClosed = facts.status == MeetActivityWire.BreakoutStatus.closed
            .rawValue ? true : nil
        activities.rooms = facts.rooms.map { room in
            let url = room.code.flatMap { URL(string: "https://meet.google.com/" + $0) }
                .flatMap { try? MeetJoinLink($0).url }
            return CallBreakoutRoom(
                id: activityHandle(room.name, kind: "room"), name: room.title, isOpen: room.open, joinURL: url
            )
        }
        applyRoomAssignments()
    }
}
