use super::{Bind, Error, Storage, projection_schema::PROJECTION_MIGRATIONS, sqlite::MISUSE};
use core::ffi::CStr;

pub(super) type Migration = (&'static [u8], &'static CStr);

#[derive(Debug, Eq, PartialEq)]
pub struct AccountDatabaseInitialization {
    /// A newly created catalog needs the host codec to reindex surviving rows.
    pub rebuild_media: bool,
}

impl Storage<'_> {
    /// Creates or upgrades an account projection and its service tables atomically.
    /// Use a write transaction on a connection with foreign keys enabled.
    pub fn initialize_account_database(
        &mut self,
        proposed_stream: &[u8],
    ) -> Result<AccountDatabaseInitialization, Error> {
        self.db.require_transaction()?;
        if self
            .db
            .statement(c"PRAGMA foreign_keys", &[])?
            .step()?
            .is_none_or(|row| row.int(0) != 1)
        {
            return Err(Error::Sqlite(MISUSE));
        }
        self.migrate_projection()?;
        self.initialize_service_schema(proposed_stream)
    }

    fn migrate_projection(&self) -> Result<(), Error> {
        let recorded = self.applied_migrations(PROJECTION_MIGRATIONS)?;
        let applied = recorded.iter().take_while(|recorded| **recorded).count();
        if recorded[applied..].contains(&true) {
            return Err(Error::IncompatibleVersion);
        }
        for (id, sql) in &PROJECTION_MIGRATIONS[applied..] {
            self.db.execute_script(sql)?;
            self.record_migration(id)?;
        }
        if applied != PROJECTION_MIGRATIONS.len()
            && self
                .db
                .statement(c"PRAGMA foreign_key_check", &[])?
                .step()?
                .is_some()
        {
            // SQLITE_CONSTRAINT_FOREIGNKEY, also returned by GRDB's migration check.
            return Err(Error::Sqlite(787));
        }
        Ok(())
    }

    pub(super) fn applied_migrations<const N: usize>(
        &self,
        plan: &[Migration; N],
    ) -> Result<[bool; N], Error> {
        self.db.execute(
            c"CREATE TABLE IF NOT EXISTS grdb_migrations (identifier TEXT NOT NULL PRIMARY KEY)",
            &[],
        )?;
        let mut recorded = [false; N];
        {
            let mut query = self
                .db
                .statement(c"SELECT identifier FROM grdb_migrations", &[])?;
            while let Some(mut row) = query.step()? {
                let id = row.text(0)?.ok_or(Error::IncompatibleVersion)?;
                let index = plan
                    .iter()
                    .position(|(known, _)| *known == id)
                    .ok_or(Error::IncompatibleVersion)?;
                recorded[index] = true;
            }
        }
        Ok(recorded)
    }

    pub(super) fn record_migration(&self, id: &[u8]) -> Result<(), Error> {
        self.db.execute(
            c"INSERT INTO grdb_migrations (identifier) VALUES (?)",
            &[Bind::Text(id)],
        )?;
        Ok(())
    }

    fn initialize_service_schema(
        &self,
        proposed_stream: &[u8],
    ) -> Result<AccountDatabaseInitialization, Error> {
        self.db.execute(
            c"CREATE TABLE IF NOT EXISTS serviceMetadata (
            id INTEGER PRIMARY KEY CHECK(id = 1), version INTEGER NOT NULL,
            stream TEXT NOT NULL, sequence INTEGER NOT NULL DEFAULT 0,
            policyRevision INTEGER NOT NULL DEFAULT 0, policy BLOB
        )",
            &[],
        )?;
        self.db.execute(
            c"INSERT OR IGNORE INTO serviceMetadata (id, version, stream) VALUES (1, 1, ?)",
            &[Bind::Text(proposed_stream)],
        )?;
        if self
            .db
            .statement(c"SELECT version = 1 FROM serviceMetadata WHERE id = 1", &[])?
            .step()?
            .is_none_or(|row| row.int(0) != 1)
        {
            return Err(Error::IncompatibleVersion);
        }
        self.db.execute_script(c"CREATE TABLE IF NOT EXISTS serviceProviderCheckpoint (
            id INTEGER PRIMARY KEY CHECK(id = 1), checkpoint BLOB, batchID TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS serviceJournal (
            sequence INTEGER PRIMARY KEY, event BLOB NOT NULL, live INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS serviceOperation (
            id TEXT PRIMARY KEY, request BLOB NOT NULL, value BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS serviceUploadReference (
            id TEXT NOT NULL, conversationID TEXT NOT NULL, value BLOB NOT NULL, expiresAt REAL NOT NULL,
            PRIMARY KEY(id, conversationID)
        );
        CREATE INDEX IF NOT EXISTS serviceUploadReferenceExpiry ON serviceUploadReference(expiresAt);")?;

        self.ensure_column(
            b"serviceMetadata",
            b"operationFloor",
            c"ALTER TABLE serviceMetadata ADD COLUMN operationFloor REAL NOT NULL DEFAULT 0",
        )?;
        self.ensure_column(
            b"serviceJournal",
            b"recordedAt",
            c"ALTER TABLE serviceJournal ADD COLUMN recordedAt REAL NOT NULL DEFAULT 0",
        )?;
        self.ensure_column(
            b"serviceOperation",
            b"expiresAt",
            c"ALTER TABLE serviceOperation ADD COLUMN expiresAt REAL",
        )?;
        self.db.execute(
            c"CREATE INDEX IF NOT EXISTS serviceOperationExpiry ON serviceOperation(expiresAt)",
            &[],
        )?;

        let rebuild_media = self
            .db
            .statement(
                c"SELECT 1 FROM sqlite_master WHERE type = 'table'
            AND name = 'serviceMediaReference' COLLATE NOCASE",
                &[],
            )?
            .step()?
            .is_none();
        self.db.execute_script(MEDIA_SCHEMA)?;
        if rebuild_media {
            self.db.execute(
                c"UPDATE serviceMediaMetadata SET entryCount = 0 WHERE id = 1",
                &[],
            )?;
        }
        self.db.execute_script(NOTIFICATION_SCHEMA)?;
        Ok(AccountDatabaseInitialization { rebuild_media })
    }

    fn ensure_column(&self, table: &[u8], column: &[u8], sql: &CStr) -> Result<(), Error> {
        let present = self
            .db
            .statement(
                c"SELECT 1 FROM pragma_table_info(?) WHERE name = ?",
                &[Bind::Text(table), Bind::Text(column)],
            )?
            .step()?
            .is_some();
        if !present {
            self.db.execute(sql, &[])?;
        }
        Ok(())
    }
}

const MEDIA_SCHEMA: &CStr = c"CREATE TABLE IF NOT EXISTS serviceMediaReference (
    sourceKey BLOB NOT NULL, originKind TEXT NOT NULL, originID TEXT NOT NULL,
    conversationID TEXT NOT NULL, canonical INTEGER NOT NULL,
    messageID TEXT REFERENCES message(id) ON DELETE CASCADE,
    memberID TEXT REFERENCES member(id) ON DELETE CASCADE,
    value BLOB NOT NULL, version TEXT NOT NULL, createdAt REAL NOT NULL,
    expiresAt REAL NOT NULL, touchedAt REAL NOT NULL,
    PRIMARY KEY(sourceKey, originKind, originID, conversationID)
);
CREATE INDEX IF NOT EXISTS serviceMediaOrigin ON serviceMediaReference(originKind, originID);
CREATE INDEX IF NOT EXISTS serviceMediaTouch ON serviceMediaReference(touchedAt);
CREATE TABLE IF NOT EXISTS serviceMediaMetadata (id INTEGER PRIMARY KEY, entryCount INTEGER NOT NULL);
INSERT OR IGNORE INTO serviceMediaMetadata SELECT 1, count(*) FROM serviceMediaReference;
CREATE TRIGGER IF NOT EXISTS serviceMediaInserted AFTER INSERT ON serviceMediaReference
    BEGIN UPDATE serviceMediaMetadata SET entryCount = entryCount + 1 WHERE id = 1; END;
CREATE TRIGGER IF NOT EXISTS serviceMediaDeleted AFTER DELETE ON serviceMediaReference
    BEGIN UPDATE serviceMediaMetadata SET entryCount = entryCount - 1 WHERE id = 1; END;";

const NOTIFICATION_SCHEMA: &CStr = c"CREATE TABLE IF NOT EXISTS serviceNotificationState (
    id INTEGER PRIMARY KEY CHECK(id = 1), sequence INTEGER NOT NULL DEFAULT 0,
    floor INTEGER NOT NULL DEFAULT 0, count INTEGER NOT NULL DEFAULT 0,
    bytes INTEGER NOT NULL DEFAULT 0
);
INSERT OR IGNORE INTO serviceNotificationState(id) VALUES(1);
CREATE TABLE IF NOT EXISTS serviceNotification (
    sequence INTEGER PRIMARY KEY, conversation TEXT NOT NULL, message TEXT, position REAL
);
CREATE TABLE IF NOT EXISTS serviceNotificationDevice (
    id TEXT PRIMARY KEY, acknowledged INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS serviceNotificationInsert AFTER INSERT ON serviceNotification BEGIN
    UPDATE serviceNotificationState SET count = count + 1,
        bytes = bytes + length(CAST(NEW.conversation AS BLOB)) +
            COALESCE(length(CAST(NEW.message AS BLOB)), 0) + 32 WHERE id = 1;
END;
CREATE TRIGGER IF NOT EXISTS serviceNotificationDelete AFTER DELETE ON serviceNotification BEGIN
    UPDATE serviceNotificationState SET count = count - 1,
        bytes = bytes - length(CAST(OLD.conversation AS BLOB)) -
            COALESCE(length(CAST(OLD.message AS BLOB)), 0) - 32 WHERE id = 1;
END;";
