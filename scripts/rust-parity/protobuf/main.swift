import Foundation

func hex(_ bytes: Data) -> String {
    "[" + bytes.map { String(format: "%02x", $0) }.joined() + "]"
}

func unhex(_ text: Substring) -> Data {
    var data = Data([0xAA, 0xBB])
    var digits = text.utf8.makeIterator()
    while let high = digits.next(), let low = digits.next() {
        let pair = String(decoding: [high, low], as: UTF8.self)
        guard let byte = UInt8(pair, radix: 16) else { fatalError("Invalid test input") }
        data.append(byte)
    }
    return data.dropFirst(2)
}

while let line = readLine() {
    let parts = line.split(separator: " ", omittingEmptySubsequences: false)
    guard parts.count == 3, let field = Int(parts[0]), let limit = Int(parts[1]) else {
        fatalError("Expected field, packed limit and hex bytes")
    }

    let data = unhex(parts[2])
    let scan = ProtoFieldScan.fields(in: data)
    let fields = scan.fields.map { "\($0.number):\($0.wireType):\($0.byteCount)" }
    let payloads = ProtoFieldScan.payloads(ofField: field, in: data).map(hex)
    let values = ProtoFieldScan.varintValues(ofField: field, in: data)
    let packed = ProtoFieldScan.packedVarintValues(in: data, limit: limit)
    let removed = ProtoFieldScan.removingVarint(field, from: data)
    print("fields \(fields.joined(separator: ",")) truncated \(scan.truncated)")
    print("payloads \(payloads.joined()) varints \(values)")
    print("packed \(packed.map { String(describing: $0) } ?? "nil") removed \(removed.map(hex) ?? "nil")")
}
