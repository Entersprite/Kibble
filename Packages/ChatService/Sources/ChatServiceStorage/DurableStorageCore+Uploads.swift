import ChatAPI
import ChatKit
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func rememberUpload(
        _ id: String, conversation: Conversation.ID, value: Data, validity: (now: Date, expiry: Date),
        in db: Database
    ) throws {
        let bytes = StorageText()
        defer { withExtendedLifetime(bytes) {} }
        try check(kibble_storage_remember_upload(
            connection(db), bytes.bytes(id), bytes.bytes(conversation.rawValue), bytes.bytes(value),
            validity.now.timeIntervalSince1970, validity.expiry.timeIntervalSince1970
        ))
    }

    static func uploadedAttachment(
        _ id: String, conversation: Conversation.ID, at date: Date, in db: Database
    ) throws -> Attachment? {
        let bytes = StorageText()
        let result = UploadDecoder()
        defer { withExtendedLifetime((bytes, result)) {} }
        try check(kibble_storage_uploaded_attachment(
            connection(db), bytes.bytes(id), bytes.bytes(conversation.rawValue), date.timeIntervalSince1970,
            Unmanaged.passUnretained(result).toOpaque(), readUpload
        ))
        return try result.value.map { try ServiceCodec.decode(Attachment.self, from: $0) }
    }
}

private final class UploadDecoder {
    var value: Data?
}

private func readUpload(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let result = Unmanaged<UploadDecoder>.fromOpaque(context).takeUnretainedValue()
    result.value = Data(UnsafeBufferPointer(start: bytes.data, count: bytes.count))
    return true
}
