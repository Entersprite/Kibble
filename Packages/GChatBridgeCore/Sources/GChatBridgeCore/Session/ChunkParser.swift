internal import KibbleCoreFFI

/// Why a chunk stream could not be framed.
///
/// The framing errors distinguish length syntax, size, and payload encoding.
public enum ChunkParserError: Error, Hashable, CustomStringConvertible {
    /// The bytes before the first newline were not a length.
    ///
    /// A count and an ASCII flag, never the bytes themselves - fix-round
    /// finding: a desynchronised stream puts mid-payload bytes here instead of
    /// a length, and a chunk payload is JSON on one line, so "everything
    /// before the first newline" can be an entire message body. Length and
    /// ASCII-ness are exactly what tells a protocol change (a still-numeric
    /// but differently-shaped prefix) apart from a broken peer (binary
    /// garbage), which is the distinction this type's own doc comment exists
    /// for - and neither can ever be message content.
    case malformedLengthPrefix(length: Int, isASCII: Bool)

    /// A length was declared that this client will not wait for.
    case declaredLengthTooLarge(String)

    /// The declared boundary did not contain complete, valid UTF-8 scalars.
    case invalidPayloadEncoding

    public var description: String {
        switch self {
        case let .malformedLengthPrefix(length, isASCII):
            "the chunk length prefix was not a number: "
                + "\(length) character(s), \(isASCII ? "ASCII" : "non-ASCII")"
        case let .declaredLengthTooLarge(length):
            "a chunk declared a length of \(length), which exceeds the limit"
        case .invalidPayloadEncoding:
            "a chunk payload did not contain valid UTF-8 at the declared boundary"
        }
    }
}

/// Reassembles the long-poll response body into discrete chunks.
///
/// The body is a sequence of `<length>\n<payload>` frames streamed to the
/// client, and the socket splits it wherever it likes: one read may carry
/// several chunks, a fragment of one, or a fragment of a single character.
///
/// ## The length counts UTF-16 code units
///
/// Not bytes, and not characters. The number is JavaScript's `String.length`,
/// which counts UTF-16 code units, so a non-BMP character — an emoji — counts
/// **two**.
///
/// This distinction was **never exercised by live traffic** (`findings.md` §4):
/// no captured chunk contained a non-BMP character, and on pure-BMP text all
/// three interpretations agree. Getting it wrong desynchronises the stream from
/// the first emoji onwards, and the symptom is not a parse error — it is
/// plausible-looking chunks with the wrong boundaries. The offline tests carry
/// the case that live data could not.
///
/// ## Decoding is incremental, deliberately
///
/// A read can end in the middle of a multi-byte UTF-8 sequence. Decoding that
/// eagerly replaces the fragment with U+FFFD and corrupts the payload one
/// character wide — which is small enough that everything downstream still
/// parses, and therefore the worst possible size. The undecodable tail is held
/// back until the rest of it arrives.
public struct ChunkParser: Sendable {
    /// The largest chunk this will wait for, in UTF-16 code units.
    ///
    /// Waiting is the right answer for a chunk still arriving and the wrong one
    /// for a length that will never be satisfied; without a bound the two are
    /// the same code path and the second grows the buffer until the process
    /// dies. 32 Mi code units is far above anything this protocol sends and far
    /// below anything that matters.
    public static let maximumChunkLength = 32 * 1024 * 1024

    /// Undecoded UTF-8 bytes, exactly as they arrived.
    ///
    /// The buffer stays in the wire's encoding rather than as text: consuming a
    /// chunk has to drop a precise number of *bytes*, and a `String` cannot say
    /// how many bytes it came from once a partial sequence is involved.
    private var buffer: [UInt8] = []

    public init() {}

    /// How much is still waiting for the rest of itself. Bytes, not characters.
    public var bufferedByteCount: Int {
        buffer.count
    }

    /// Appends a raw read and returns every chunk it completed.
    ///
    /// Returns an empty array for a read that completes nothing, which is
    /// ordinary rather than exceptional — the handshake's first chunk routinely
    /// spans several reads.
    public mutating func chunks(from newBytes: some Sequence<UInt8>) throws -> [String] {
        buffer.append(contentsOf: newBytes)
        var consumed = 0
        defer { buffer.removeFirst(consumed) }

        var completed: [String] = []
        while true {
            let frame = buffer.withUnsafeBufferPointer { bytes in
                let pending = UnsafeBufferPointer(rebasing: bytes[consumed...])
                return kibble_webchannel_inspect(pending.baseAddress, pending.count)
            }

            switch Int(frame.status) {
            case KIBBLE_FRAME_INCOMPLETE:
                return completed
            case KIBBLE_FRAME_COMPLETE:
                let payload = (consumed + frame.payload_start) ..< (consumed + frame.end)
                completed.append(String(decoding: buffer[payload], as: UTF8.self))
                consumed += frame.end
            case KIBBLE_FRAME_MALFORMED_LENGTH:
                let prefix = String(decoding: buffer[consumed ..< consumed + frame.end], as: UTF8.self)
                // Preserve Swift's character count and content-free diagnostics.
                throw ChunkParserError.malformedLengthPrefix(
                    length: prefix.count, isASCII: prefix.allSatisfy(\.isASCII)
                )
            case KIBBLE_FRAME_LENGTH_TOO_LARGE:
                let digits = String(decoding: buffer[consumed ..< consumed + frame.end], as: UTF8.self)
                throw ChunkParserError.declaredLengthTooLarge(digits)
            default:
                throw ChunkParserError.invalidPayloadEncoding
            }
        }
    }
}
