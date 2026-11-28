import Foundation
internal import KibbleCoreFFI

/// How an `/api/` response body was actually encoded.
///
/// Reported rather than swallowed. §3.6 found the response is raw binary
/// **despite** the `X-Goog-Encode-Response-If-Executable: base64` header, which
/// directly contradicts the reference's comment at `client.py:635`. A client
/// that silently copes with either learns nothing; one that reports which it got
/// turns the next run into a measurement.
public enum APIResponseEncoding: String, Sendable, Hashable {
    case raw
    case base64
}

/// Turning a response body into the protobuf bytes inside it.
///
/// §3.6's instruction is to **accept both** encodings. "Try base64, fall back to
/// raw" is not enough on its own, because a short protobuf can be accidentally
/// valid base64 - so the guess is structural and the other option is always kept
/// as a fallback for the caller to try.
public enum APIResponseBody {
    /// One way of reading the body, and what it would mean.
    public struct Candidate: Sendable, Hashable {
        public let bytes: Data
        public let encoding: APIResponseEncoding
    }

    /// Every reading worth trying, best guess first.
    ///
    /// The caller tries them in order and takes the first that parses. Both are
    /// offered whenever the body *could* be base64, because being wrong about
    /// that must cost a retry rather than the response.
    ///
    /// Decodes with `.ignoreUnknownCharacters` so the decoder is no stricter
    /// than `looksBase64`, which already tolerates whitespace - see that
    /// function's doc comment for why whitespace must not disqualify a body.
    public static func candidates(_ data: Data) -> [Candidate] {
        guard !data.isEmpty else { return [] }
        guard looksBase64(data),
              let decoded = Data(base64Encoded: data, options: .ignoreUnknownCharacters)
        else {
            return [Candidate(bytes: data, encoding: .raw)]
        }
        return [
            Candidate(bytes: decoded, encoding: .base64),
            Candidate(bytes: data, encoding: .raw)
        ]
    }

    /// Whether the body is *shaped* like base64: every non-whitespace byte in
    /// the alphabet, and a length - after whitespace is discounted - that is a
    /// multiple of four.
    ///
    /// A structural test rather than a decode attempt, because
    /// `Data(base64Encoded:)` is lenient enough to accept things that were never
    /// base64 - and on this protocol a wrong guess about the encoding surfaces
    /// as an unintelligible decode error pointing at the wrong layer entirely.
    ///
    /// Whitespace is stripped before either check runs. Measured against
    /// `Data(base64Encoded:)`: a trailing newline or 76-column MIME wrapping -
    /// both plausible shapes for a base64 body, not corner cases - fail the
    /// default decoder outright, and a naive alphabet check that excludes
    /// whitespace would reject them before decoding is even attempted. §3.6 is
    /// the reason this file exists at all: an assumption about encoding turned
    /// out wrong, so on a shape we have not yet observed live, erring generous
    /// is the correct side to be wrong on.
    static func looksBase64(_ data: Data) -> Bool {
        data.withUnsafeBytes { buffer in
            let bytes = buffer.bindMemory(to: UInt8.self)
            return kibble_api_looks_base64(bytes.baseAddress, bytes.count)
        }
    }
}
