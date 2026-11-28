use super::{Bind, Error, Storage};
use crate::journal::{fits_page, plan_replay};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JournalPage {
    Replace,
    Replay { delivered: u64, has_more: bool },
}

impl Storage<'_> {
    /// Reads the stream identifier and its sequence from the same SQLite row.
    pub fn account_checkpoint(
        &self,
        read_stream: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<u64, Error> {
        let mut query = self.db.statement(
            c"SELECT stream, sequence FROM serviceMetadata WHERE id = 1",
            &[],
        )?;
        let mut row = query.step()?.ok_or(Error::Codec)?;
        let sequence = u64::try_from(row.int(1)).map_err(|_| Error::Codec)?;
        read_stream(row.text(0)?.ok_or(Error::Codec)?)?;
        Ok(sequence)
    }

    /// The host must resolve cursor scope and its end checkpoint within this
    /// transaction. Bytes delivered here describe replay, never live arrivals.
    pub fn read_journal(
        &self,
        cursor: Option<u64>,
        end: u64,
        limit: i64,
        mut read: impl FnMut(u64, &[u8]) -> Result<(), Error>,
    ) -> Result<JournalPage, Error> {
        self.db.require_transaction()?;
        if cursor.is_none() {
            return Ok(JournalPage::Replace);
        }
        let first = self
            .db
            .statement(c"SELECT MIN(sequence) FROM serviceJournal", &[])?
            .step()?
            .and_then(|row| row.optional_int(0));
        let Some(plan) = plan_replay(cursor, end, first, limit) else {
            return Ok(JournalPage::Replace);
        };
        let after = i64::try_from(plan.after).map_err(|_| Error::Codec)?;
        let mut page = self.db.statement(
            c"SELECT sequence, event FROM serviceJournal WHERE sequence > ? ORDER BY sequence LIMIT ?",
            &[Bind::Int(after), Bind::Int(plan.limit as i64)],
        )?;
        let mut delivered = plan.after;
        let mut count = 0;
        let mut used = 0;
        while let Some(mut row) = page.step()? {
            let sequence = u64::try_from(row.int(0)).map_err(|_| Error::Codec)?;
            let event = row.blob(1)?.ok_or(Error::Codec)?;
            if !fits_page(count, used, event.len()) {
                break;
            }
            read(sequence, event)?;
            count += 1;
            used += event.len();
            delivered = sequence;
        }
        Ok(JournalPage::Replay {
            delivered,
            has_more: delivered < end,
        })
    }
}
