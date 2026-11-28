use super::{Bind, Error, Storage};

pub struct ScopedTyping<'a> {
    pub conversation: &'a [u8],
    pub thread: &'a [u8],
    pub member: &'a [u8],
    pub version: Option<i64>,
    pub typing: bool,
}

pub struct ReceiptPosition<'a> {
    pub member: &'a [u8],
    pub micros: i64,
}

pub enum ThreadChange {
    Counted { messages: i64, unread: Option<i64> },
    Read(f64),
    MarkedUnread(Option<f64>),
    Followed(bool),
}

impl Storage<'_> {
    pub fn set_scoped_typing(&mut self, update: &ScopedTyping<'_>) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"INSERT INTO activityTyping VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(conversationID, threadID, memberID) DO UPDATE
                SET version = excluded.version, isTyping = excluded.isTyping
            WHERE activityTyping.version IS NULL OR excluded.version IS NULL
                OR excluded.version >= activityTyping.version",
            &[
                Bind::Text(update.conversation),
                Bind::Text(update.thread),
                Bind::Text(update.member),
                update.version.map_or(Bind::Null, Bind::Int),
                Bind::Int(i64::from(update.typing)),
            ],
        )?;
        self.db.execute(
            c"DELETE FROM activityTyping WHERE isTyping = 0 AND rowid NOT IN (
                SELECT rowid FROM activityTyping WHERE isTyping = 0 ORDER BY rowid DESC LIMIT 512
            )",
            &[],
        )?;
        Ok(())
    }

    pub fn set_typing(
        &mut self,
        conversation: &[u8],
        member: &[u8],
        typing: bool,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let sql = if typing {
            c"INSERT INTO typing (conversationID, memberID) VALUES (?, ?)
            ON CONFLICT(conversationID, memberID) DO UPDATE SET conversationID = excluded.conversationID"
        } else {
            c"DELETE FROM typing WHERE conversationID = ? AND memberID = ?"
        };
        self.db
            .execute(sql, &[Bind::Text(conversation), Bind::Text(member)])?;
        Ok(())
    }

    pub fn clear_typing(&mut self) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(c"DELETE FROM activityTyping", &[])?;
        self.db.execute(c"DELETE FROM typing", &[])?;
        Ok(())
    }

    pub fn set_read_receipts<'a>(
        &mut self,
        conversation: &[u8],
        enabled: Option<bool>,
        positions: impl Iterator<Item = Result<ReceiptPosition<'a>, Error>>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let args = &[Bind::Text(conversation)];
        let removed = self
            .db
            .statement(
                c"SELECT isRemoved FROM conversationActionState WHERE id = ?",
                args,
            )?
            .step()?
            .is_some_and(|row| row.int(0) != 0);
        if removed {
            return Ok(());
        }
        if let Some(enabled) = enabled {
            self.db.execute(
                c"INSERT INTO receiptAvailability VALUES (?, ?)
                ON CONFLICT(conversationID) DO UPDATE SET enabled = excluded.enabled
                WHERE enabled <> excluded.enabled",
                &[Bind::Text(conversation), Bind::Int(i64::from(enabled))],
            )?;
        }
        let disabled = self
            .db
            .statement(
                c"SELECT enabled FROM receiptAvailability WHERE conversationID = ?",
                args,
            )?
            .step()?
            .is_some_and(|row| row.int(0) == 0);
        if disabled {
            self.db
                .execute(c"DELETE FROM readReceipt WHERE conversationID = ?", args)?;
            return Ok(());
        }
        for position in positions {
            let position = position?;
            self.db.execute(
                c"INSERT INTO readReceipt VALUES (?, ?, ?)
                ON CONFLICT(conversationID, memberID) DO UPDATE SET positionMicros = excluded.positionMicros
                WHERE excluded.positionMicros > readReceipt.positionMicros",
                &[Bind::Text(conversation), Bind::Text(position.member), Bind::Int(position.micros)],
            )?;
        }
        Ok(())
    }

    pub fn apply_thread_change(
        &mut self,
        conversation: &[u8],
        thread: &[u8],
        change: ThreadChange,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let args = [Bind::Text(conversation), Bind::Text(thread)];
        let (sql, value) = match change {
            ThreadChange::Counted { messages, unread } => {
                self.db.execute(
                    c"INSERT INTO thread (conversationID, id, messageCount, unreadCount) VALUES (?, ?, ?, ?)
                    ON CONFLICT(conversationID, id) DO UPDATE SET messageCount = excluded.messageCount,
                        unreadCount = COALESCE(excluded.unreadCount, thread.unreadCount)",
                    &[
                        Bind::Text(conversation), Bind::Text(thread), Bind::Int(messages),
                        unread.map_or(Bind::Null, Bind::Int),
                    ],
                )?;
                return Ok(());
            }
            ThreadChange::Read(position) => {
                self.db.execute(
                    c"INSERT INTO thread (conversationID, id, readPosition) VALUES (?, ?, ?)
                    ON CONFLICT(conversationID, id) DO UPDATE SET readPosition = MAX(
                        COALESCE(thread.readPosition, excluded.readPosition), excluded.readPosition
                    )",
                    &[Bind::Text(conversation), Bind::Text(thread), Bind::Real(position)],
                )?;
                self.db.execute(
                    c"UPDATE thread SET unreadCount = 0
                    WHERE conversationID = ? AND id = ? AND unreadCount > 0 AND NOT EXISTS (
                        SELECT 1 FROM message
                        WHERE message.conversationID = thread.conversationID AND message.threadID = thread.id
                            AND message.isDeleted = 0
                            AND message.sender IS NOT (SELECT localMemberID FROM syncState WHERE id = 1)
                            AND message.createdAt > thread.readPosition
                    )",
                    &args,
                )?;
                return Ok(());
            }
            ThreadChange::MarkedUnread(at) => (
                c"INSERT INTO thread (conversationID, id, markedUnreadAt) VALUES (?, ?, ?)
                ON CONFLICT(conversationID, id) DO UPDATE SET markedUnreadAt = excluded.markedUnreadAt",
                at.map_or(Bind::Null, Bind::Real),
            ),
            ThreadChange::Followed(followed) => (
                c"INSERT INTO thread (conversationID, id, isFollowed) VALUES (?, ?, ?)
                ON CONFLICT(conversationID, id) DO UPDATE SET isFollowed = excluded.isFollowed",
                Bind::Int(i64::from(followed)),
            ),
        };
        self.db
            .execute(sql, &[Bind::Text(conversation), Bind::Text(thread), value])?;
        Ok(())
    }

    pub fn set_unread_threads(&mut self, conversation: &[u8], unread: bool) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"UPDATE conversation SET hasUnreadThread = ? WHERE id = ?",
            &[Bind::Int(i64::from(unread)), Bind::Text(conversation)],
        )?;
        Ok(())
    }
}
