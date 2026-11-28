import Foundation
internal import KibbleCoreFFI

/// Binary resource messages on the negotiated Meet captions channel.
public enum MeetCaptionWire {
    public enum Command: Sendable {
        case configure
        case subscribe

        var requestField: UInt64 {
            self == .configure ? 2 : 3
        }

        var responseField: Int {
            Int(requestField + 1)
        }
    }

    public enum CommandError: Error, Sendable { case rejected }

    public struct Resource: Sendable, Equatable {
        public let id: UInt64
        public let version: UInt64
    }

    public struct Languages: Sendable, Equatable {
        public let live: [String]
        public let translations: [String: [String]]
        /// A device report can update live languages without including translation rows.
        public let includesTranslationRows: Bool

        public var isEmpty: Bool {
            live.isEmpty && translations.isEmpty
        }
    }

    public struct Settings: Sendable {
        public let version: UInt64
        public let languages: Languages
    }

    public struct Updates: Sendable {
        public let captions: [Change]
        public let settings: [Settings]
    }

    public struct Caption: Sendable, Equatable {
        public let resource: Resource
        public let text: String
        public let speaker: String
        public let displayLanguage: String?
        public let spokenLanguage: String?
        public let isFinal: Bool
    }

    public enum Change: Sendable, Equatable {
        case caption(Caption)
        case deletion(Resource)

        public var resource: Resource {
            switch self {
            case let .caption(caption): caption.resource
            case let .deletion(resource): resource
            }
        }
    }

    public static func subscribe(sequence: UInt64) throws -> Data {
        try MeetDataBridge.write(KIBBLE_MEET_WRITE_SUBSCRIBE, sequence: sequence)
    }

    public static func configure(
        spokenLanguage: String, displayLanguage: String, automaticLanguage: Bool = false, sequence: UInt64
    ) throws -> Data {
        try MeetDataBridge.write(
            KIBBLE_MEET_WRITE_CAPTION_CONFIG, sequence: sequence, option: automaticLanguage,
            first: spokenLanguage, second: displayLanguage
        )
    }

    public static func disable(sequence: UInt64) throws -> Data {
        try MeetDataBridge.write(KIBBLE_MEET_WRITE_CAPTION_DISABLE, sequence: sequence)
    }

    public static func matches(_ data: Data, command: Command, sequence: UInt64) -> Bool {
        responseStatus(data, command: command, sequence: sequence) != nil
    }

    public static func confirm(_ data: Data, command: Command, sequence: UInt64) throws {
        guard let code = responseStatus(data, command: command, sequence: sequence) else {
            throw MeetCallWire.WireError.malformedResponse
        }
        guard code == 0 else { throw CommandError.rejected }
    }

    public static func updates(_ data: Data) throws -> Updates {
        var builder = UpdateBuilder()
        let status = withUnsafeMutablePointer(to: &builder) { target in
            MeetDataBridge.read(data) { input in
                kibble_meet_caption_updates(input, target) { context, row in
                    guard let context, let row else { return }
                    context.assumingMemoryBound(to: UpdateBuilder.self).pointee.append(row.pointee)
                }
            }
        }
        try MeetDataBridge.check(status)
        return Updates(captions: builder.captions, settings: builder.settings)
    }

    public static func acknowledge(_ resources: [Resource]) -> Data {
        var data = Data()
        let values = resources.prefix(128).map { KibbleMeetCaptionResource(id: $0.id, version: $0.version) }
        withUnsafeMutablePointer(to: &data) { target in
            values.withUnsafeBufferPointer {
                kibble_meet_caption_acknowledge($0.baseAddress, $0.count, target, MeetDataBridge.append)
            }
        }
        return data
    }

    public static func acknowledgeSettings(_ versions: [UInt64]) -> Data {
        var data = Data()
        withUnsafeMutablePointer(to: &data) { target in
            versions.withUnsafeBufferPointer {
                kibble_meet_caption_acknowledge_settings(
                    $0.baseAddress,
                    $0.count,
                    target,
                    MeetDataBridge.append
                )
            }
        }
        return data
    }

    static func languages(
        in data: Data, live: Int = 1, alternate: Int = 2, pairs: Int = 3
    ) throws -> Languages {
        var builder = LanguageBuilder()
        let result = withUnsafeMutablePointer(to: &builder) { target in
            MeetDataBridge.read(data) { input in
                kibble_meet_caption_languages(
                    input, UInt64(live), UInt64(alternate), UInt64(pairs), target, LanguageBuilder.visit
                )
            }
        }
        guard result.present else { throw MeetCallWire.WireError.malformedResponse }
        return Languages(
            live: builder.live,
            translations: builder.translations,
            includesTranslationRows: result.value != 0
        )
    }

    private static func responseStatus(_ data: Data, command: Command, sequence: UInt64) -> UInt64? {
        MeetDataBridge.read(data) { MeetDataBridge.value(kibble_meet_caption_status(
            $0,
            command == .subscribe,
            sequence
        )) }
    }

    static func validLanguage(_ value: String) -> Bool {
        MeetDataBridge.read(Data(value.utf8), kibble_meet_language_valid)
    }

    private struct UpdateBuilder {
        var captions: [Change] = []
        var settings: [Settings] = []

        mutating func append(_ row: KibbleMeetCaptionUpdate) {
            let resource = Resource(id: row.resource.id, version: row.resource.version)
            switch Int(row.kind) {
            case KIBBLE_MEET_CAPTION:
                captions.append(.caption(Caption(
                    resource: resource, text: MeetDataBridge.text(row.text) ?? "",
                    speaker: MeetDataBridge.text(row.speaker) ?? String(row.speaker_number),
                    displayLanguage: MeetDataBridge.text(row.display_language),
                    spokenLanguage: MeetDataBridge.text(row.spoken_language), isFinal: row.is_final
                )))
            case KIBBLE_MEET_CAPTION_DELETE:
                captions.append(.deletion(resource))
            case KIBBLE_MEET_CAPTION_SETTINGS:
                guard let bytes = row.text.data,
                      let languages = try? MeetCaptionWire.languages(in: Data(
                          bytes: bytes,
                          count: row.text.len
                      ))
                else { return }
                settings.append(Settings(version: resource.version, languages: languages))
            default:
                break
            }
        }
    }

    private struct LanguageBuilder {
        static let visit: KibbleMeetLanguageVisitor = { context, spoken, display in
            guard let context, let display = MeetDataBridge.text(display) else { return }
            context.assumingMemoryBound(to: LanguageBuilder.self).pointee.append(
                spoken: MeetDataBridge.text(spoken), display: display
            )
        }

        var live: [String] = []
        var translations: [String: [String]] = [:]

        mutating func append(spoken: String?, display: String) {
            if let spoken {
                translations[spoken, default: []].append(display)
            } else {
                live.append(display)
            }
        }
    }
}
