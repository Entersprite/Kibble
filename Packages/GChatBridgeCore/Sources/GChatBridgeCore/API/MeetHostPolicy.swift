import Foundation
internal import KibbleCoreFFI

/// Portable Meet policy facts. Native effects and presentation remain with the call host.
public enum MeetHostPolicy {
    public struct Observation {
        public let management: Bool?
        public let reactionsLocked: Bool?
        public let chat: Bool?
        public let chatWithDefault: Bool?
        public let screen: Bool?
        public let microphone: Bool?
        public let camera: Bool?
        public let waitingRoom: Bool?
        public let joiningBeforeHost: Bool?
        public let joinRequests: Bool?
        public let preset: MeetActivityWire.AccessPreset?
        public let availablePresets: [MeetActivityWire.AccessPreset]
        public let savedChat: Bool?
        public let savedChatWithDefault: Bool?
        public let savedScreen: Bool?
        public let savedJoiningBeforeHost: Bool?
        public let savedJoinRequests: Bool?
        public let savedPreset: MeetActivityWire.AccessPreset?
        public let continuousChat: String?

        fileprivate init(_ row: KibbleMeetHostPolicy) {
            management = MeetHostPolicy.flag(row.management)
            reactionsLocked = MeetHostPolicy.flag(row.reactions_locked)
            chat = MeetHostPolicy.flag(row.chat)
            chatWithDefault = MeetHostPolicy.flag(row.chat_with_default)
            screen = MeetHostPolicy.flag(row.screen)
            microphone = MeetHostPolicy.flag(row.microphone)
            camera = MeetHostPolicy.flag(row.camera)
            waitingRoom = MeetHostPolicy.flag(row.waiting_room)
            joiningBeforeHost = MeetHostPolicy.flag(row.joining_before_host)
            joinRequests = MeetHostPolicy.flag(row.join_requests)
            preset = MeetActivityWire.AccessPreset(wireValue: UInt64(row.preset))
            availablePresets = MeetActivityWire.AccessPreset.allCases
                .filter { row.presets & $0.policyMask != 0 }
            savedChat = MeetHostPolicy.flag(row.saved_chat)
            savedChatWithDefault = MeetHostPolicy.flag(row.saved_chat_with_default)
            savedScreen = MeetHostPolicy.flag(row.saved_screen)
            savedJoiningBeforeHost = MeetHostPolicy.flag(row.saved_joining_before_host)
            savedJoinRequests = MeetHostPolicy.flag(row.saved_join_requests)
            savedPreset = MeetActivityWire.AccessPreset(wireValue: UInt64(row.saved_preset))
            continuousChat = MeetDataBridge.text(row.continuous_chat)
        }
    }

    public static func observe(_ space: Data) -> Observation {
        MeetDataBridge.read(space) { Observation(kibble_meet_host_observe($0)) }
    }

    private static func flag(_ value: UInt8) -> Bool? {
        switch value {
        case 1: false
        case 2: true
        default: nil
        }
    }

    private static func wire(_ value: Bool?) -> UInt8 {
        value.map { $0 ? 2 : 1 } ?? 0
    }

    static func write(
        space: String, request: UUID, setting: MeetActivityWire.HostSetting? = nil,
        preset: MeetActivityWire.AccessPreset? = nil, enabled: Bool = false
    ) throws -> Data {
        var body = Data()
        let status = withUnsafeMutablePointer(to: &body) { output in
            MeetDataBridge.read(Data(space.utf8)) { space in
                MeetDataBridge.read(Data(request.uuidString.utf8)) { request in
                    kibble_meet_host_write(
                        space, request, setting?.wireValue ?? 0, UInt8(preset?.wireValue ?? 0),
                        enabled, output, MeetDataBridge.append
                    )
                }
            }
        }
        try MeetDataBridge.check(status)
        return body
    }

    public static func acceptsGrant(previous: UInt64?, version: UInt64, enabled: Bool) -> Bool {
        kibble_meet_host_grant(previous != nil, previous ?? 0, version, enabled)
    }

    public static func acceptsRole(
        previous: MeetActivityCollections.HostAccess?, observed: MeetActivityCollections.HostAccess
    ) -> Bool {
        kibble_meet_host_role(
            previous != nil, previous?.version ?? 0, previous?.role?.rawValue ?? 0,
            observed.version, observed.role?.rawValue ?? 0
        )
    }

    public enum Admission: UInt8 {
        case organizer = 1
        case cohost

        public var actions: [String] {
            self == .organizer ? ["respondToAdmission", "respondToAdmissions"] : ["respondToAdmission"]
        }

        public func canAdmit(_ state: UInt64) -> Bool {
            kibble_meet_host_can_admit(rawValue, state)
        }
    }

    public static func admission(
        role: MeetDeviceWire.Role?, available: Bool, management: Bool
    ) -> Admission? {
        Admission(rawValue: kibble_meet_host_admission(role?.rawValue ?? 0, available, management))
    }

    public enum RouteDecision: UInt8 {
        case keep, replace, clear
    }

    public static func route(previous: UInt64?, version: UInt64, same: Bool) -> RouteDecision {
        RouteDecision(
            rawValue: kibble_meet_host_route(previous != nil, previous ?? 0, version, same)
        ) ?? .keep
    }

    public struct Permissions {
        public let chat: Bool
        public let microphone: Bool
        public let camera: Bool
        public let screen: Bool
    }

    public struct Restrictions {
        let chat: Bool?
        let legacyLock: Bool
        let microphone: Bool?
        let camera: Bool?
        let screen: Bool?

        public init(chat: Bool?, legacyLock: Bool, microphone: Bool?, camera: Bool?, screen: Bool?) {
            self.chat = chat
            self.legacyLock = legacyLock
            self.microphone = microphone
            self.camera = camera
            self.screen = screen
        }
    }

    public static func permissions(role: MeetDeviceWire.Role?, restrictions: Restrictions) -> Permissions {
        let value = kibble_meet_host_permissions(
            role?.rawValue ?? 0, wire(restrictions.chat), restrictions.legacyLock,
            wire(restrictions.microphone), wire(restrictions.camera), wire(restrictions.screen)
        )
        return Permissions(
            chat: value.chat,
            microphone: value.microphone,
            camera: value.camera,
            screen: value.screen
        )
    }

    public struct SavedSettings {
        let chat: Bool?
        let screen: Bool?
        let joining: Bool?
        let requests: Bool?

        public init(chat: Bool?, screen: Bool?, joining: Bool?, requests: Bool?) {
            self.chat = chat
            self.screen = screen
            self.joining = joining
            self.requests = requests
        }
    }

    public static func confirms(
        _ setting: MeetActivityWire.HostSetting, enabled: Bool, displayed: Bool?,
        activeChat: Bool?, saved: SavedSettings
    ) -> Bool {
        let report = KibbleMeetHostConfirmation(
            displayed: wire(displayed), active_chat: wire(activeChat), saved_chat: wire(saved.chat),
            saved_screen: wire(saved.screen), saved_joining: wire(saved.joining),
            saved_requests: wire(saved.requests)
        )
        return kibble_meet_host_confirms(setting.wireValue, enabled, report)
    }

    public static func beforeSnapshot() -> [String] {
        var result: [String] = []
        withUnsafeMutablePointer(to: &result) { kibble_meet_host_before_snapshot($0, collectAction) }
        return result
    }

    public struct ActionInput {
        public var role: MeetDeviceWire.Role?
        public var denied: Set<String> = []
        public var unavailable: Set<Int> = []
        public var activePreset: MeetActivityWire.AccessPreset?
        public var availablePresets: [MeetActivityWire.AccessPreset] = []
        public var hasHostSettings = false
        public var management = false
        public var canRemove = false
        public var canPinEveryone = false
        public var waitingRoom = false
        public var joiningKnown = false
        public var joinRequestsKnown = false
        public var chatKnown = false
        public var screenKnown = false
        public var microphoneKnown = false
        public var cameraKnown = false
        public var keepHand = false
        public var channelsKnown = false
        public var messages = false
        public var reactions = false
        public var captions = false
        public var chatAllowed = false
        public var waitingChatAllowed = false
        public var reactionsLocked = false
        public var pollsAccepting = false
        public var questionsAccepting = false
        public var roomsOpen = false
        public var roomsClosing = false

        public init() {}
    }

    public static func actions(_ input: ActionInput) -> (names: [String], publishesSettings: Bool) {
        let denied = input.denied.reduce(into: UInt64(0)) { bits, name in
            bits |= MeetDataBridge.read(Data(name.utf8), kibble_meet_host_action_mask)
        }
        let unavailable = input.unavailable.reduce(into: UInt16(0)) { bits, field in
            if (0 ..< 16).contains(field) {
                bits |= (1 << field)
            }
        }
        let presets = input.availablePresets.reduce(into: UInt8(0)) { $0 |= $1.policyMask }
        let raw = KibbleMeetHostActionPolicy(
            role: input.role?.rawValue ?? 0, denied: denied, unavailable: unavailable,
            active_preset: input.activePreset?.policyMask ?? 0, available_presets: presets,
            has_host_settings: input.hasHostSettings, management: input.management,
            can_remove: input.canRemove, can_pin_everyone: input.canPinEveryone,
            waiting_room: input.waitingRoom,
            joining_known: input.joiningKnown, join_requests_known: input.joinRequestsKnown,
            chat_known: input.chatKnown, screen_known: input.screenKnown,
            microphone_known: input.microphoneKnown, camera_known: input.cameraKnown,
            keep_hand: input.keepHand, channels_known: input.channelsKnown, messages: input.messages,
            reactions: input.reactions, captions: input.captions, chat_allowed: input.chatAllowed,
            waiting_chat_allowed: input.waitingChatAllowed, reactions_locked: input.reactionsLocked,
            polls_accepting: input.pollsAccepting, questions_accepting: input.questionsAccepting,
            rooms_open: input.roomsOpen, rooms_closing: input.roomsClosing
        )
        var names: [String] = []
        let show = withUnsafeMutablePointer(to: &names) { kibble_meet_host_actions(raw, $0, collectAction) }
        return (names, show)
    }

    private static let collectAction: KibbleMeetVisitHostAction = { output, name in
        guard let output, let action = MeetDataBridge.text(name) else { return }
        output.assumingMemoryBound(to: [String].self).pointee.append(action)
    }
}
