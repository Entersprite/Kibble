import Foundation

func decodeHex(_ line: String) -> [UInt8] {
    var bytes: [UInt8] = []
    var digits = line.utf8.makeIterator()
    while let high = digits.next(), let low = digits.next() {
        let text = String(decoding: [high, low], as: UTF8.self)
        guard let byte = UInt8(text, radix: 16) else { fatalError("Invalid test input") }
        bytes.append(byte)
    }
    return bytes
}

var parser = ChunkParser()
while let line = readLine() {
    do {
        let chunks = try parser.chunks(from: decodeHex(line))
        let payloads = chunks.map { chunk in
            "[" + chunk.utf8.map { String(format: "%02x", $0) }.joined() + "]"
        }.joined()
        print("ok \(parser.bufferedByteCount) \(payloads)")
    } catch {
        print("error \(parser.bufferedByteCount) \(error)")
        break
    }
}
