use super::{Bind, Error, Storage};

/// Encoded text uses the legacy SQLite column format.
pub enum ProjectionState<'a> {
    Connection(&'a [u8]),
    LocalMember(&'a [u8]),
    LastError(Option<&'a [u8]>),
    Availability(&'a [u8]),
    MeetingLoading(bool),
    MentionBackfill {
        running: bool,
        failed: i64,
    },
    ResourceSync {
        key: &'a [u8],
        value: Option<&'a [u8]>,
    },
    ClearEphemeral {
        idle: &'a [u8],
    },
}

impl Storage<'_> {
    pub fn write_projection_state(&mut self, update: ProjectionState<'_>) -> Result<(), Error> {
        self.db.require_transaction()?;
        let (sql, value) = match update {
            ProjectionState::Connection(value) => (
                c"UPDATE syncState SET connectionState = ? WHERE id = 1",
                Bind::Text(value),
            ),
            ProjectionState::LocalMember(value) => (
                c"UPDATE syncState SET localMemberID = ? WHERE id = 1",
                Bind::Text(value),
            ),
            ProjectionState::LastError(value) => (
                c"UPDATE syncState SET lastError = ? WHERE id = 1",
                value.map_or(Bind::Null, Bind::Text),
            ),
            ProjectionState::Availability(value) => (
                c"UPDATE syncState SET availability = ? WHERE id = 1",
                Bind::Text(value),
            ),
            ProjectionState::MeetingLoading(loading) => {
                self.db.execute(
                    c"UPDATE syncState SET meetingMetadataLoading = ?1 WHERE id = 1 AND meetingMetadataLoading <> ?1",
                    &[Bind::Int(i64::from(loading))],
                )?;
                return Ok(());
            }
            ProjectionState::MentionBackfill { running, failed } => {
                self.db.execute(
                    c"UPDATE syncState SET mentionBackfillRunning = ?1, mentionBackfillFailed = ?2
                    WHERE id = 1 AND (mentionBackfillRunning <> ?1 OR mentionBackfillFailed <> ?2)",
                    &[Bind::Int(i64::from(running)), Bind::Int(failed)],
                )?;
                return Ok(());
            }
            ProjectionState::ResourceSync {
                key,
                value: Some(value),
            } => {
                self.db.execute(
                    c"INSERT INTO resourceSync (key, value) VALUES (?, ?)
                    ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value <> excluded.value",
                    &[Bind::Text(key), Bind::Text(value)],
                )?;
                return Ok(());
            }
            ProjectionState::ResourceSync { key, value: None } => {
                (c"DELETE FROM resourceSync WHERE key = ?", Bind::Text(key))
            }
            ProjectionState::ClearEphemeral { idle } => return self.clear_ephemeral(idle),
        };
        self.db.execute(sql, &[value])?;
        Ok(())
    }

    fn clear_ephemeral(&mut self, idle: &[u8]) -> Result<(), Error> {
        for sql in [
            c"DELETE FROM resourceSync", c"DELETE FROM activityTyping",
            c"DELETE FROM receiptAvailability", c"DELETE FROM readReceipt", c"DELETE FROM typing",
            c"UPDATE member SET presence = NULL, doNotDisturbUntil = NULL, status = NULL, calendar = NULL",
        ] {
            self.db.execute(sql, &[])?;
        }
        self.db.execute(
            c"UPDATE syncState SET connectionState = ?, lastError = NULL, availability = NULL,
                mentionBackfillRunning = 0, mentionBackfillFailed = 0, meetingMetadataLoading = 0
            WHERE id = 1",
            &[Bind::Text(idle)],
        )?;
        Ok(())
    }

    pub fn set_meeting_metadata(
        &mut self,
        conversation: &[u8],
        kind: &[u8],
        meeting: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"UPDATE conversation SET meeting = ?1 WHERE id = ?2 AND kind = ?3 AND meeting IS NOT ?1",
            &[meeting.map_or(Bind::Null, Bind::Text), Bind::Text(conversation), Bind::Text(kind)],
        )?;
        Ok(())
    }

    pub fn replace_pins(&mut self, conversation: &[u8], value: &[u8]) -> Result<(), Error> {
        self.db.require_transaction()?;
        if value.len() > 2 * 1024 * 1024 {
            return Err(Error::PinSnapshotTooLarge);
        }
        self.db.execute(
            c"INSERT INTO messagePins(conversationID, value)
            SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM conversation WHERE id = ?1)
            ON CONFLICT(conversationID) DO UPDATE SET value = excluded.value
            WHERE value <> excluded.value",
            &[Bind::Text(conversation), Bind::Text(value)],
        )?;
        Ok(())
    }

    pub fn invalidate_replica_history(&mut self) -> Result<(), Error> {
        self.db.require_transaction()?;
        let epoch = self
            .db
            .statement(c"SELECT epoch FROM replicaHistory WHERE id = 1", &[])?
            .step()?
            .and_then(|row| row.optional_int(0))
            .filter(|epoch| *epoch >= 0)
            .ok_or(Error::HistoryUnavailable)?;
        let next = epoch.checked_add(1).ok_or(Error::HistoryExhausted)?;
        self.db.execute(
            c"UPDATE replicaHistory SET epoch = ? WHERE id = 1",
            &[Bind::Int(next)],
        )?;
        Ok(())
    }

    pub fn invalidate_conversation_history<'a>(
        &mut self,
        ids: impl ExactSizeIterator<Item = Result<&'a [u8], Error>>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        if ids.len() == 0 {
            return Ok(());
        }
        self.db.execute_text_list(
            c"UPDATE message SET replicaHistoryEpoch = -1 WHERE conversationID IN (",
            c") AND replicaHistoryEpoch <> -1",
            &[],
            ids,
        )
    }

    pub fn reconcile_thread<'a>(
        &mut self,
        conversation: &[u8],
        thread: &[u8],
        keeping: impl ExactSizeIterator<Item = Result<&'a [u8], Error>>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute_text_list(
            c"DELETE FROM message WHERE conversationID = ? AND threadID = ? AND id NOT LIKE 'local/%' AND id NOT IN (",
            c")", &[Bind::Text(conversation), Bind::Text(thread)], keeping,
        )
    }
}
