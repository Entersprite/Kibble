import GRDB

extension SQLiteAccountStorage {
    static func rebuildMediaCatalog(_ db: Database) throws {
        let ids = try DurableStorageCore.mediaOriginIDs(.message, in: db)
        while let id = try ids.next() {
            do {
                try indexStoredMedia(id, db: db)
            } catch is DecodingError {
                // A malformed cached body grants no media access; retain the body for recovery.
                try DurableStorageCore.removeMessageMedia(id, in: db)
            }
        }
        let members = try DurableStorageCore.mediaOriginIDs(.member, in: db)
        while let id = try members.next() {
            try indexProfileMedia(id, member: true, db: db)
        }
        let conversations = try DurableStorageCore.mediaOriginIDs(.conversation, in: db)
        while let id = try conversations.next() {
            try indexProfileMedia(id, member: false, db: db)
        }
        try trimMediaCatalog(db)
    }

    static func trimMediaCatalog(_ db: Database) throws {
        try DurableStorageCore.purgeMedia(.overflow, in: db)
    }
}
