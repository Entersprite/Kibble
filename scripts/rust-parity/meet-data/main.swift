import Foundation

func hex(_ bytes: Data) -> String {
    bytes.map { String(format: "%02x", $0) }.joined()
}

func bytes(_ value: Substring) -> Data {
    var input = value.utf8.makeIterator()
    var data = Data([0xAA, 0xBB])
    while let high = input.next(), let low = input.next() {
        let pair = String(decoding: [high, low], as: UTF8.self)
        guard let byte = UInt8(pair, radix: 16) else { fatalError("Invalid fixture hex") }
        data.append(byte)
    }
    return data.dropFirst(2)
}

func outcome(_ run: () throws -> String) -> String {
    do { return try run() }
    catch MeetCallWire.WireError.malformedResponse { return "malformed" }
    catch MeetCallWire.WireError.invalidIdentifier { return "invalid" }
    catch MeetCaptionWire.CommandError.rejected { return "rejected" }
    catch MeetActivityDataWire.MessageError.rejected { return "rejected" }
    catch { return "unexpected" }
}

func languages(_ value: MeetCaptionWire.Languages) -> String {
    let live = value.live.map { hex(Data($0.utf8)) }.joined(separator: ",")
    let pairs = value.translations.sorted(by: { $0.key < $1.key }).map { speaker, displays in
        speaker + "=" + displays.joined(separator: ",")
    }.joined(separator: "/")
    return "live=[\(live)] pairs=[\(pairs)] supplied=\(value.includesTranslationRows)"
}

func unpack(_ parts: [Substring]) throws -> String {
    let sequence = UInt64(parts[1]) ?? 0
    let data = bytes(parts[2])
    let text = String(decoding: data, as: UTF8.self)
    switch parts[0] {
    case "react":
        return try hex(MeetActivityDataWire.reaction(text, sequence: sequence))
    case "chat", "wait":
        return try hex(MeetActivityDataWire.chat(
            text, sequence: sequence, recipient: parts[0] == "wait" ? .waitingRoom : .everyone
        ))
    case "pin", "unpin":
        return try hex(MeetActivityDataWire.updateChatPin(
            name: text, pinned: parts[0] == "pin", sequence: sequence
        ))
    case "subscribe":
        return try hex(MeetCaptionWire.subscribe(sequence: sequence))
    case "configure", "auto":
        return try hex(MeetCaptionWire.configure(
            spokenLanguage: text, displayLanguage: String(decoding: bytes(parts[3]), as: UTF8.self),
            automaticLanguage: parts[0] == "auto", sequence: sequence
        ))
    case "disable":
        return try hex(MeetCaptionWire.disable(sequence: sequence))
    case "receipt":
        let matched = MeetActivityDataWire.isChatResponse(data, sequence: sequence)
        let shape = MeetActivityDataWire.chatResponseShape(data, sequence: sequence)
        let revision = MeetActivityDataWire.chatCreateRevision(data, sequence: sequence)
        let message = outcome { try hex(MeetActivityDataWire.chatResponse(data, sequence: sequence)) }
        let waiting = outcome { try hex(MeetActivityDataWire.chatResponse(
            data, sequence: sequence, recipient: .waitingRoom
        )) }
        return "\(matched) \(shape) \(revision ?? 0) [\(message)] [\(waiting)]"
    case "pinreply":
        let name = String(decoding: bytes(parts[3]), as: UTF8.self)
        let pin = try MeetActivityDataWire.chatPinRevision(data, sequence: sequence, name: name, pinned: true)
        return String(describing: pin)
    case "facts":
        let publicText = MeetActivityDataWire.isPublicChatText(data)
        let waiting = MeetActivityDataWire.isWaitingRoomChatText(data)
        let pin = MeetActivityDataWire.publicChatPin(in: data)
        let time = MeetActivityDataWire.chatTimestamp(data)?.timeIntervalSince1970
        return "\(publicText) \(waiting) \(String(describing: pin)) \(String(describing: time))"
    case "reactions":
        return try MeetActivityDataWire.reactions(data).map { row in
            [row.emoji, row.device, row.displayName].map { hex(Data($0.utf8)) }.joined(separator: ":")
        }.joined(separator: ",")
    case "capreply":
        return [MeetCaptionWire.Command.configure, .subscribe].map { command in
            let matches = MeetCaptionWire.matches(data, command: command, sequence: sequence)
            let confirm = outcome {
                try MeetCaptionWire.confirm(data, command: command, sequence: sequence)
                return "ok"
            }
            return "\(matches):\(confirm)"
        }.joined(separator: " ")
    case "updates":
        let result = try MeetCaptionWire.updates(data)
        let changes = result.captions.map { change -> String in
            let resource = change.resource
            var value = "\(resource.id):\(resource.version)"
            if case let .caption(caption) = change {
                value += ":" + [
                    caption.text, caption.speaker, caption.displayLanguage ?? "-", caption.spokenLanguage ?? "-"
                ].map { hex(Data($0.utf8)) }.joined(separator: ":") + ":\(caption.isFinal)"
            }
            return value
        }.joined(separator: ",")
        let settings = result.settings.map { "\($0.version):\(languages($0.languages))" }.joined(separator: ";")
        let ack = MeetCaptionWire.acknowledge(result.captions.map(\.resource))
            + MeetCaptionWire.acknowledgeSettings(result.settings.map(\.version))
        return "changes=[\(changes)] settings=[\(settings)] ack=\(hex(ack))"
    case "languages":
        return try languages(MeetCaptionWire.languages(in: data))
    default:
        fatalError("Unknown fixture operation")
    }
}

while let line = readLine() {
    let parts = line.split(separator: " ", omittingEmptySubsequences: false)
    print(outcome { try unpack(parts) })
}
