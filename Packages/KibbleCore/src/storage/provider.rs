use super::{Bind, Error, Storage};

pub struct ProviderBatch<'a> {
    pub id: &'a [u8],
    pub previous: Option<&'a [u8]>,
    pub checkpoint: Option<&'a [u8]>,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct MessageVersion {
    pub edited_at: f64,
    pub has_edit: bool,
    pub deleted: bool,
}

pub fn accepts_message_version(current: MessageVersion, incoming: MessageVersion) -> bool {
    incoming.deleted
        || (!current.deleted
            && (!current.has_edit
                || (incoming.has_edit
                    && incoming.edited_at.partial_cmp(&current.edited_at)
                        != Some(core::cmp::Ordering::Less))))
}

impl Storage<'_> {
    #[cfg(feature = "service-host")]
    pub(crate) fn current_message_version(
        &self,
        id: &[u8],
    ) -> Result<Option<MessageVersion>, Error> {
        self.db.require_transaction()?;
        let mut query = self.db.statement(
            c"SELECT editedAt, isDeleted FROM currentMessage WHERE id = ?",
            &[Bind::Text(id)],
        )?;
        Ok(query.step()?.map(|row| {
            let edited = row.optional_real(0);
            MessageVersion {
                edited_at: edited.unwrap_or(0.0),
                has_edit: edited.is_some(),
                deleted: row.int(1) != 0,
            }
        }))
    }

    pub fn provider_checkpoint(
        &self,
        read: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut select = self.db.statement(
            c"SELECT checkpoint FROM serviceProviderCheckpoint WHERE id = 1",
            &[],
        )?;
        if let Some(mut row) = select.step()? {
            if let Some(checkpoint) = row.blob(0)? {
                read(checkpoint)?;
            }
        }
        Ok(())
    }

    /// Authorize a new batch or recognize an exact replay, inside the same
    /// transaction that will apply the projection and persist the checkpoint.
    pub fn check_provider_batch(
        &self,
        batch: &ProviderBatch<'_>,
        equivalent_id: impl FnOnce(&[u8], &[u8]) -> bool,
    ) -> Result<bool, Error> {
        self.db.require_transaction()?;
        let mut select = self.db.statement(
            c"SELECT batchID, checkpoint FROM serviceProviderCheckpoint WHERE id = 1",
            &[],
        )?;
        let mut row = select.step()?;
        let duplicate = if let Some(row) = &mut row {
            row.text(0)?
                .is_some_and(|id| id == batch.id || equivalent_id(id, batch.id))
        } else {
            false
        };
        let checkpoint = match &mut row {
            Some(row) => row.blob(1)?,
            None => None,
        };
        if duplicate {
            return if checkpoint == batch.checkpoint {
                Ok(false)
            } else {
                Err(Error::Conflict)
            };
        }
        if checkpoint == batch.previous {
            Ok(true)
        } else {
            Err(Error::ResynchronizationRequired)
        }
    }

    pub fn commit_provider_checkpoint(&mut self, batch: &ProviderBatch<'_>) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"INSERT INTO serviceProviderCheckpoint (id, checkpoint, batchID) VALUES (1, ?, ?)
              ON CONFLICT(id) DO UPDATE SET checkpoint = excluded.checkpoint, batchID = excluded.batchID",
            &[batch.checkpoint.map_or(Bind::Null, Bind::Blob), Bind::Text(batch.id)],
        )?;
        Ok(())
    }
}
