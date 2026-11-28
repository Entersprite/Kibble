import Foundation

/// The stand-alone Swift reference needs only these small helpers from the
/// broader Meet activity modules. The production targets compile the real types.
enum MeetCallWire {
    enum WireError: Error { case invalidIdentifier, malformedResponse }
}

enum MeetActivityWire {
    static func validateText(_ text: String, maximum: Int) throws {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              text.utf8.count <= maximum, !text.contains("\0")
        else { throw MeetCallWire.WireError.invalidIdentifier }
    }
}

enum MeetActivityCollections {
    static func has(_ field: Int, _ data: Data) -> Bool {
        ProtoFieldScan.fields(in: data).fields.contains { $0.number == field }
    }

    static func text(_ field: Int, _ data: Data) -> String? {
        guard let value = try? MeetProto.payload(field, data), value.count <= 16000,
              let text = String(data: value, encoding: .utf8), !text.contains("\0") else { return nil }
        return text
    }
}

enum MeetDeviceWire {
    static func validDevice(_ value: String) -> Bool {
        let sections = value.components(separatedBy: "/devices/")
        guard sections.count == 2, sections[0].hasPrefix("spaces/") else { return false }
        return [sections[0].dropFirst(7), Substring(sections[1])].allSatisfy {
            (1 ... 128).contains($0.utf8.count) && $0.utf8.allSatisfy { byte in
                (48 ... 57).contains(byte) || (65 ... 90).contains(byte) || (97 ... 122).contains(byte)
                    || byte == 45 || byte == 95
            }
        }
    }

    static func validMediaSession(_ value: String) -> Bool {
        let prefix = "mediasessions/"
        let identifier = value.dropFirst(prefix.count).utf8
        return value.hasPrefix(prefix) && !identifier.isEmpty && identifier.count <= 128
            && identifier.allSatisfy { (48 ... 57).contains($0) || (65 ... 90).contains($0)
                || (97 ... 122).contains($0) || $0 == 45 || $0 == 95
            }
    }
}
