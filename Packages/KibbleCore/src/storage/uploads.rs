use super::{Bind, Error, Storage};

impl Storage<'_> {
    pub fn remember_upload(
        &mut self,
        id: &[u8],
        conversation: &[u8],
        value: &[u8],
        now: f64,
        expiry: f64,
    ) -> Result<(), Error> {
        if value.len() > 64 * 1024 {
            return Err(Error::FrameTooLarge);
        }
        self.db.require_transaction()?;
        self.db.execute(
            c"DELETE FROM serviceUploadReference WHERE expiresAt <= ?",
            &[Bind::Real(now)],
        )?;
        let admitted = self
            .db
            .statement(
                c"
            SELECT EXISTS(SELECT 1 FROM serviceUploadReference WHERE id = ? AND conversationID = ?)
                   OR (SELECT COUNT(*) FROM serviceUploadReference) < 4096
        ",
                &[Bind::Text(id), Bind::Text(conversation)],
            )?
            .step()?
            .is_some_and(|row| row.int(0) != 0);
        if !admitted {
            return Err(Error::Overloaded);
        }
        self.db.execute(c"
            INSERT INTO serviceUploadReference(id, conversationID, value, expiresAt) VALUES (?, ?, ?, ?)
            ON CONFLICT(id, conversationID) DO UPDATE SET value = excluded.value, expiresAt = excluded.expiresAt
        ", &[Bind::Text(id), Bind::Text(conversation), Bind::Blob(value), Bind::Real(expiry)])?;
        Ok(())
    }

    pub fn uploaded_attachment(
        &self,
        id: &[u8],
        conversation: &[u8],
        now: f64,
        read: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut query = self.db.statement(c"
            SELECT value FROM serviceUploadReference WHERE id = ? AND conversationID = ? AND expiresAt > ?
        ", &[Bind::Text(id), Bind::Text(conversation), Bind::Real(now)])?;
        if let Some(mut row) = query.step()? {
            read(row.blob(0)?.ok_or(Error::Codec)?)?;
        }
        Ok(())
    }
}
