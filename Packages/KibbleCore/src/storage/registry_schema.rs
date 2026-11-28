use super::{Bind, Error, Storage, schema::Migration};

pub struct LegacyLinkFields<'a> {
    pub phase: &'a [u8],
    pub born_at: Option<f64>,
}

pub trait LegacyLinkCodec {
    /// Decode the stored link record without accessing the database.
    fn inspect(&mut self, record: &[u8]) -> Result<LegacyLinkFields<'_>, Error>;
}

impl Storage<'_> {
    /// Initialize or upgrade a registry inside the caller's write transaction.
    pub fn initialize_registry(&mut self, codec: &mut impl LegacyLinkCodec) -> Result<(), Error> {
        self.db.require_transaction()?;
        let applied = self.applied_migrations(&REGISTRY_MIGRATIONS)?;
        // The default policy migration was added after v6 and may be missing
        // from a valid older registry that already records v5 and v6.
        let [first, second, third, fourth, defaults, fifth, sixth] = applied;
        let chain = [first, second, third, fourth, fifth, sixth];
        let prefix = chain.iter().take_while(|applied| **applied).count();
        if chain[prefix..].contains(&true) || (defaults && prefix < 4) {
            return Err(Error::IncompatibleVersion);
        }
        for ((id, sql), applied) in REGISTRY_MIGRATIONS.iter().zip(applied) {
            if !applied {
                self.db.execute_script(sql)?;
                if *id == b"accountRegistry6" {
                    self.backfill_registry_links(codec)?;
                }
                self.record_migration(id)?;
            }
        }
        Ok(())
    }

    fn backfill_registry_links(&self, codec: &mut impl LegacyLinkCodec) -> Result<(), Error> {
        let mut after = None;
        loop {
            // Finalize the read before writing. Index updates cannot disrupt
            // the next row, even for old records with still-unknown phases.
            let mut select = match after {
                None => self.db.statement(
                    c"SELECT rowid, record FROM accountLink ORDER BY rowid LIMIT 1",
                    &[],
                )?,
                Some(after) => self.db.statement(
                    c"SELECT rowid, record FROM accountLink WHERE rowid > ? ORDER BY rowid LIMIT 1",
                    &[Bind::Int(after)],
                )?,
            };
            let Some(mut row) = select.step()? else {
                return Ok(());
            };
            let rowid = row.int(0);
            let value = codec.inspect(row.blob(1)?.ok_or(Error::Codec)?)?;
            drop(select);
            self.db.execute(
                c"UPDATE accountLink SET phase = ?, bornAt = ? WHERE rowid = ?",
                &[
                    Bind::Text(value.phase),
                    value.born_at.map_or(Bind::Null, Bind::Real),
                    Bind::Int(rowid),
                ],
            )?;
            after = Some(rowid);
        }
    }
}

const REGISTRY_MIGRATIONS: [Migration; 7] = [
    (b"accountRegistry1", cr#"CREATE TABLE "connectedAccount" ("id" TEXT PRIMARY KEY, "principal" TEXT NOT NULL, "identity" TEXT NOT NULL, "record" BLOB NOT NULL, UNIQUE ("principal", "identity"))"#),
    (b"accountRegistry2", cr#"CREATE TABLE "retiredAccount" ("id" TEXT PRIMARY KEY)"#),
    (b"accountRegistry3", cr#"CREATE TABLE "accountLink" ("id" TEXT PRIMARY KEY, "principal" TEXT NOT NULL, "device" TEXT NOT NULL, "operation" TEXT NOT NULL, "record" BLOB NOT NULL, UNIQUE ("principal", "device", "operation"))"#),
    (b"accountRegistry4", cr#"CREATE TABLE "personalPolicy" ("principal" TEXT NOT NULL, "identity" TEXT NOT NULL, "revision" INTEGER NOT NULL, "settings" BLOB NOT NULL, PRIMARY KEY ("principal", "identity"))"#),
    (b"accountRegistry7DefaultPolicy", cr#"CREATE TABLE "defaultPolicy" ("principal" TEXT PRIMARY KEY, "revision" INTEGER NOT NULL, "settings" BLOB NOT NULL)"#),
    (b"accountRegistry5", c"CREATE TABLE registryLifecycle (
        id INTEGER PRIMARY KEY CHECK(id = 1), removalRevision INTEGER NOT NULL
    );
    INSERT INTO registryLifecycle (id, removalRevision) VALUES (1, 0);
    CREATE TABLE retiredIdentity (
        principal TEXT NOT NULL, identity TEXT NOT NULL, account TEXT NOT NULL,
        revision INTEGER NOT NULL, PRIMARY KEY(principal, identity)
    );"),
    (b"accountRegistry6", c"ALTER TABLE registryLifecycle ADD COLUMN linkFloor REAL NOT NULL DEFAULT 0;
    ALTER TABLE accountLink ADD COLUMN phase TEXT;
    ALTER TABLE accountLink ADD COLUMN bornAt REAL;
    CREATE INDEX accountLinkHistory ON accountLink(phase, bornAt);"),
];
