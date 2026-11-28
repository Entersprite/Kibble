use super::{Bind, Error, Limits, OperationBirth, Storage};

const RECORD_LIMIT: i64 = 16 * 1024;
const EXPIRED_LINKS: &core::ffi::CStr = c"SELECT id FROM accountLink
    WHERE phase IN ('completed', 'canceled', 'alreadyConnected') AND bornAt < ?";

pub struct RegistryLink<'a> {
    pub id: &'a [u8],
    pub principal: &'a [u8],
    pub device: &'a [u8],
    pub operation: &'a [u8],
    pub record: &'a [u8],
    pub phase: &'a [u8],
    pub born_at: Option<f64>,
}

impl Storage<'_> {
    pub fn registry_links(
        &self,
        mut read: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut select = self
            .db
            .statement(c"SELECT record FROM accountLink ORDER BY id", &[])?;
        while let Some(mut row) = select.step()? {
            read(row.blob(0)?.ok_or(Error::Codec)?)?;
        }
        Ok(())
    }

    pub fn registry_link(
        &self,
        id: &[u8],
        read: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut select = self.db.statement(
            c"SELECT record FROM accountLink WHERE id = ?",
            &[Bind::Text(id)],
        )?;
        if let Some(mut row) = select.step()? {
            read(row.blob(0)?.ok_or(Error::Codec)?)?;
        }
        Ok(())
    }

    /// `validate_existing` checks the typed immutable intent in legacy records.
    pub fn save_registry_link(
        &mut self,
        link: &RegistryLink<'_>,
        validate_existing: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        if link.record.len() > RECORD_LIMIT as usize {
            return Err(Error::FrameTooLarge);
        }
        self.registry_link(link.id, validate_existing)?;
        self.db.execute(
            c"INSERT INTO accountLink (id, principal, device, operation, record, phase, bornAt)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(id) DO UPDATE SET record = excluded.record, phase = excluded.phase, bornAt = excluded.bornAt",
            &[
                Bind::Text(link.id), Bind::Text(link.principal), Bind::Text(link.device),
                Bind::Text(link.operation), Bind::Blob(link.record), Bind::Text(link.phase),
                link.born_at.map_or(Bind::Null, Bind::Real),
            ],
        )?;
        Ok(())
    }

    pub fn prune_registry_links(
        &mut self,
        limits: Limits,
        now: f64,
        mut removed: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let floor = self.advance_link_floor(limits, now)?;
        {
            let mut select = self.db.statement(EXPIRED_LINKS, &[Bind::Real(floor)])?;
            while let Some(mut row) = select.step()? {
                removed(row.text(0)?.ok_or(Error::Codec)?)?;
            }
        }
        self.db.execute(
            c"DELETE FROM accountLink WHERE phase IN ('completed', 'canceled', 'alreadyConnected')
            AND bornAt < ?",
            &[Bind::Real(floor)],
        )?;
        Ok(())
    }

    pub fn admit_registry_link(
        &mut self,
        id: &[u8],
        principal: &[u8],
        birth: OperationBirth,
        limits: Limits,
        now: f64,
    ) -> Result<(), Error> {
        let floor = self.advance_link_floor(limits, now)?;
        if id.is_empty() || id.len() > 128 {
            return Err(Error::Invalid);
        }
        match birth {
            OperationBirth::Invalid => return Err(Error::Invalid),
            OperationBirth::Timed(birth) if birth < floor => return Err(Error::Expired),
            OperationBirth::Timed(birth) if birth > floor + limits.maximum_age + 300.0 => {
                return Err(Error::Invalid);
            }
            OperationBirth::Timed(_) => {}
            OperationBirth::Legacy => {
                let mut select = self.db.statement(
                    c"SELECT COUNT(*) FROM accountLink WHERE principal = ? AND bornAt IS NULL",
                    &[Bind::Text(principal)],
                )?;
                if select.step()?.map_or(0, |row| row.int(0)) >= limits.legacy_operation_count {
                    return Err(Error::Overloaded);
                }
            }
        }
        let mut select = self.db.statement(
            c"SELECT COUNT(*) FROM accountLink WHERE principal = ?",
            &[Bind::Text(principal)],
        )?;
        let count = select.step()?.map_or(0, |row| row.int(0));
        if count >= limits.operation_count || count >= limits.operation_bytes / RECORD_LIMIT {
            return Err(Error::Overloaded);
        }
        Ok(())
    }

    fn advance_link_floor(&self, limits: Limits, now: f64) -> Result<f64, Error> {
        self.db.require_transaction()?;
        let previous = self
            .db
            .statement(c"SELECT linkFloor FROM registryLifecycle WHERE id = 1", &[])?
            .step()?
            .map_or(0.0, |row| row.real(0));
        let floor = previous.max(now - limits.maximum_age);
        self.db.execute(
            c"UPDATE registryLifecycle SET linkFloor = ? WHERE id = 1",
            &[Bind::Real(floor)],
        )?;
        Ok(floor)
    }
}
