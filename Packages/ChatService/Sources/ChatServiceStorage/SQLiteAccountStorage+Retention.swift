import GRDB

extension SQLiteAccountStorage {
    func pruneRetention(_ db: Database) throws {
        try DurableStorageCore.prune(limits, now: retentionClock().timeIntervalSince1970, in: db)
    }
}
