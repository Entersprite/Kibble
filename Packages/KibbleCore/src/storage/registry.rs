use super::{Bind, Error, Storage};

pub struct RegistryAccount<'a> {
    pub id: &'a [u8],
    pub principal: &'a [u8],
    pub identity: &'a [u8],
}

impl Storage<'_> {
    pub fn registry_accounts(
        &self,
        mut read: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut select = self
            .db
            .statement(c"SELECT record FROM connectedAccount ORDER BY id", &[])?;
        while let Some(mut row) = select.step()? {
            read(row.blob(0)?.ok_or(Error::Codec)?)?;
        }
        Ok(())
    }

    pub fn registry_account(
        &self,
        id: &[u8],
        read: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut select = self.db.statement(
            c"SELECT record FROM connectedAccount WHERE id = ?",
            &[Bind::Text(id)],
        )?;
        if let Some(mut row) = select.step()? {
            read(row.blob(0)?.ok_or(Error::Codec)?)?;
        }
        Ok(())
    }

    pub fn save_registry_account(
        &mut self,
        account: &RegistryAccount<'_>,
        record: &[u8],
        removing: bool,
        equivalent_id: impl FnOnce(&[u8], &[u8]) -> bool,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        if self
            .db
            .statement(
                c"SELECT 1 FROM retiredAccount WHERE id = ?",
                &[Bind::Text(account.id)],
            )?
            .step()?
            .is_some()
        {
            return Err(Error::Conflict);
        }
        self.db.execute(
            c"INSERT INTO connectedAccount (id, principal, identity, record) VALUES (?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET record = excluded.record
            WHERE principal = excluded.principal AND identity = excluded.identity",
            &[
                Bind::Text(account.id),
                Bind::Text(account.principal),
                Bind::Text(account.identity),
                Bind::Blob(record),
            ],
        )?;
        if self.db.changes() != 1 {
            return Err(Error::Conflict);
        }
        if removing {
            self.mark_retiring(account, equivalent_id)?;
        }
        Ok(())
    }

    /// `stored` is decoded from the current row in this write transaction.
    pub fn remove_registry_account(
        &mut self,
        id: &[u8],
        stored: Option<&RegistryAccount<'_>>,
        equivalent_id: impl FnOnce(&[u8], &[u8]) -> bool,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        if let Some(stored) = stored {
            self.mark_retiring(stored, equivalent_id)?;
        }
        self.db.execute(
            c"INSERT OR IGNORE INTO retiredAccount (id) VALUES (?)",
            &[Bind::Text(id)],
        )?;
        self.db.execute(
            c"DELETE FROM connectedAccount WHERE id = ?",
            &[Bind::Text(id)],
        )?;
        Ok(())
    }

    pub fn registry_removal_revision(&self) -> Result<i64, Error> {
        let mut select = self.db.statement(
            c"SELECT removalRevision FROM registryLifecycle WHERE id = 1",
            &[],
        )?;
        Ok(select.step()?.map_or(0, |row| row.int(0)))
    }

    pub fn validate_registry_link(
        &self,
        principal: &[u8],
        identity: &[u8],
        admitted: i64,
    ) -> Result<(), Error> {
        if admitted < 0 {
            return Err(Error::Invalid);
        }
        let mut select = self.db.statement(
            c"SELECT revision FROM retiredIdentity WHERE principal = ? AND identity = ?",
            &[Bind::Text(principal), Bind::Text(identity)],
        )?;
        let retired = select.step()?.map_or(0, |row| row.int(0));
        if admitted < retired {
            Err(Error::StaleAccount)
        } else {
            Ok(())
        }
    }

    fn mark_retiring(
        &self,
        account: &RegistryAccount<'_>,
        equivalent_id: impl FnOnce(&[u8], &[u8]) -> bool,
    ) -> Result<(), Error> {
        {
            let mut select = self.db.statement(
                c"SELECT account FROM retiredIdentity WHERE principal = ? AND identity = ?",
                &[Bind::Text(account.principal), Bind::Text(account.identity)],
            )?;
            if let Some(mut row) = select.step()? {
                if row
                    .text(0)?
                    .is_some_and(|id| id == account.id || equivalent_id(id, account.id))
                {
                    return Ok(());
                }
            }
        }
        let revision = self
            .registry_removal_revision()?
            .checked_add(1)
            .ok_or(Error::Overloaded)?;
        self.db.execute(
            c"UPDATE registryLifecycle SET removalRevision = ? WHERE id = 1",
            &[Bind::Int(revision)],
        )?;
        self.db.execute(c"INSERT INTO retiredIdentity (principal, identity, account, revision) VALUES (?, ?, ?, ?)
            ON CONFLICT(principal, identity) DO UPDATE SET account = excluded.account, revision = excluded.revision", &[
                Bind::Text(account.principal), Bind::Text(account.identity), Bind::Text(account.id), Bind::Int(revision),
            ])?;
        Ok(())
    }
}
