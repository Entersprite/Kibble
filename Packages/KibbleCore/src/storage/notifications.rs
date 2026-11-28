use super::{Bind, Error, Storage};

pub struct Notification<'a> {
    pub sequence: i64,
    pub conversation: &'a [u8],
    pub message: Option<&'a [u8]>,
    pub read_position: Option<f64>,
}

#[derive(Debug, Eq, PartialEq)]
#[repr(C)]
pub struct NotificationPage {
    pub checkpoint: i64,
    pub reset: bool,
}

impl Storage<'_> {
    pub fn append_notification(
        &mut self,
        conversation: &[u8],
        message: Option<&[u8]>,
        read_position: Option<f64>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let next = self
            .notification_sequence()?
            .checked_add(1)
            .ok_or(Error::Overloaded)?;
        self.db.execute(
            c"UPDATE serviceNotificationState SET sequence = ? WHERE id = 1",
            &[Bind::Int(next)],
        )?;
        self.db.execute(
            c"INSERT INTO serviceNotification VALUES (?, ?, ?, ?)",
            &[
                Bind::Int(next),
                Bind::Text(conversation),
                message.map_or(Bind::Null, Bind::Text),
                read_position.map_or(Bind::Null, Bind::Real),
            ],
        )?;
        self.trim_notifications()
    }

    pub(crate) fn notification_sequence(&self) -> Result<i64, Error> {
        let mut select = self.db.statement(
            c"SELECT sequence FROM serviceNotificationState WHERE id = 1",
            &[],
        )?;
        Ok(select.step()?.map_or(0, |row| row.int(0)))
    }

    fn trim_notifications(&self) -> Result<(), Error> {
        loop {
            let over_budget = self.db.statement(
                c"SELECT count > 512 OR bytes > 8388608 FROM serviceNotificationState WHERE id = 1",
                &[],
            )?.step()?.is_some_and(|row| row.int(0) != 0);
            if !over_budget {
                return Ok(());
            }
            let first = self
                .db
                .statement(
                    c"SELECT sequence FROM serviceNotification ORDER BY sequence LIMIT 1",
                    &[],
                )?
                .step()?
                .ok_or(Error::Codec)?
                .int(0);
            self.db.execute(
                c"DELETE FROM serviceNotification WHERE sequence = ?",
                &[Bind::Int(first)],
            )?;
            self.db.execute(
                c"UPDATE serviceNotificationState SET floor = ? WHERE id = 1",
                &[Bind::Int(first)],
            )?;
        }
    }

    pub fn initialize_notifications(&mut self, device: &[u8]) -> Result<(), Error> {
        if device.is_empty() || device.len() > 128 {
            return Err(Error::Invalid);
        }
        self.db.require_transaction()?;
        if self
            .db
            .statement(
                c"SELECT acknowledged FROM serviceNotificationDevice WHERE id = ?",
                &[Bind::Text(device)],
            )?
            .step()?
            .is_some()
        {
            return Ok(());
        }
        let devices = self
            .db
            .statement(c"SELECT COUNT(*) FROM serviceNotificationDevice", &[])?
            .step()?
            .ok_or(Error::Codec)?
            .int(0);
        if devices >= 64 {
            return Err(Error::Overloaded);
        }
        self.db.execute(
            c"INSERT INTO serviceNotificationDevice(id, acknowledged)
                SELECT ?, sequence FROM serviceNotificationState WHERE id = 1",
            &[Bind::Text(device)],
        )?;
        Ok(())
    }

    /// Read the cursor, retention floor, and ordered page in one transaction.
    pub fn notifications(
        &self,
        device: &[u8],
        mut read: impl FnMut(Notification<'_>) -> Result<(), Error>,
    ) -> Result<NotificationPage, Error> {
        self.db.require_transaction()?;
        let (acknowledged, floor, latest) = {
            let mut select = self.db.statement(
                c"SELECT acknowledged, floor, sequence FROM serviceNotificationDevice, serviceNotificationState
                  WHERE serviceNotificationDevice.id = ? AND serviceNotificationState.id = 1",
                &[Bind::Text(device)],
            )?;
            let row = select.step()?.ok_or(Error::NotAuthorized)?;
            (row.int(0), row.int(1), row.int(2))
        };
        if acknowledged < floor {
            return Ok(NotificationPage {
                checkpoint: latest,
                reset: true,
            });
        }
        let mut page = self.db.statement(
            c"SELECT sequence, position, conversation, message
              FROM serviceNotification WHERE sequence > ? ORDER BY sequence LIMIT 32",
            &[Bind::Int(acknowledged)],
        )?;
        let mut checkpoint = acknowledged;
        while let Some(mut row) = page.step()? {
            checkpoint = row.int(0);
            let read_position = row.optional_real(1);
            let (conversation, message) = row.text_pair(2, 3)?;
            read(Notification {
                sequence: checkpoint,
                conversation,
                message,
                read_position,
            })?;
        }
        Ok(NotificationPage {
            checkpoint,
            reset: false,
        })
    }

    pub fn acknowledge_notifications(&mut self, device: &[u8], through: i64) -> Result<(), Error> {
        self.db.require_transaction()?;
        if through < 0 || through > self.notification_sequence()? {
            return Err(Error::Invalid);
        }
        self.db.execute(
            c"UPDATE serviceNotificationDevice SET acknowledged = MAX(acknowledged, ?) WHERE id = ?",
            &[Bind::Int(through), Bind::Text(device)],
        )?;
        if self.db.changes() != 1 {
            return Err(Error::NotAuthorized);
        }
        Ok(())
    }
}
