import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB

extension SQLiteAccountStorage: ServiceUploadReferences {
    public func rememberUpload(
        _ attachment: Attachment, in conversation: Conversation.ID, at date: Date, until expiry: Date
    ) throws {
        let value = try ServiceCodec.encode(attachment)
        guard value.count <= ServiceBinaryLimits.maximumHeaderBytes
        else { throw ServiceFailure.frameTooLarge }
        try database.write { db in
            try DurableStorageCore.rememberUpload(
                attachment.id, conversation: conversation, value: value, validity: (date, expiry), in: db
            )
        }
    }

    public func uploadedAttachment(
        _ id: String, in conversation: Conversation.ID, at date: Date
    ) throws -> Attachment? {
        try database.read { db in
            try DurableStorageCore.uploadedAttachment(id, conversation: conversation, at: date, in: db)
        }
    }
}
