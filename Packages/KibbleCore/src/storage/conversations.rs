use super::{Bind, Error, Storage, sqlite::Row};

#[derive(Clone, Copy)]
pub struct Conversation<'a> {
    pub id: &'a [u8],
    pub kind: &'a [u8],
    pub title: Option<&'a [u8]>,
    pub avatar: Option<&'a [u8]>,
    pub last_activity: Option<f64>,
    pub unread_count: i64,
    pub has_unread: bool,
    pub muted: bool,
    pub mute_until: Option<f64>,
    pub notification_level: &'a [u8],
    pub threaded: bool,
    pub member_count: Option<i64>,
    pub replies_enabled: bool,
    pub has_unread_thread: bool,
    pub last_read: Option<f64>,
    pub marked_unread: Option<f64>,
    pub cleared_before: Option<f64>,
    pub latest_root: Option<f64>,
    pub meeting: Option<&'a [u8]>,
}

pub enum ConversationWrite {
    Snapshot,
    Classification,
    Restore,
}

impl Storage<'_> {
    pub fn retain_conversations<'a>(
        &mut self,
        ids: impl ExactSizeIterator<Item = Result<&'a [u8], Error>>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        // Membership cascades. History survives an incomplete directory view.
        self.db.execute_text_list(
            c"DELETE FROM conversation WHERE id NOT IN (",
            c")",
            &[],
            ids,
        )
    }

    pub fn write_conversation<'a>(
        &mut self,
        mut snapshot: Conversation<'_>,
        write: ConversationWrite,
        members: impl ExactSizeIterator<Item = Result<&'a [u8], Error>> + Clone,
        equivalent: impl Fn(&[u8], &[u8]) -> bool,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let id = [Bind::Text(snapshot.id)];
        match write {
            ConversationWrite::Classification if self.has_conversation(snapshot.id)? => {
                self.db.execute(
                    c"UPDATE conversation SET kind = ?1 WHERE id = ?2 AND kind <> ?1",
                    &[Bind::Text(snapshot.kind), Bind::Text(snapshot.id)],
                )?;
                return Ok(());
            }
            ConversationWrite::Restore => {
                self.db.execute(
                    c"UPDATE conversationActionState SET isRemoved = 0 WHERE id = ?",
                    &id,
                )?;
            }
            _ => {}
        }
        if !self.may_restore_conversation(snapshot.id, snapshot.latest_root)? {
            return Ok(());
        }
        let mut prior = self.db.statement(
            c"SELECT lastActivity, lastReadAt, kind, meeting FROM conversation WHERE id = ?",
            &id,
        )?;
        if let Some(mut row) = prior.step()? {
            snapshot.last_activity = most_recent(snapshot.last_activity, row.optional_real(0));
            snapshot.last_read = snapshot.last_read.or(row.optional_real(1));
            let meeting = if snapshot.meeting.is_none()
                && equivalent(snapshot.kind, b"meetChat")
                && row
                    .text(2)?
                    .is_some_and(|kind| equivalent(snapshot.kind, kind))
            {
                row.text(3)?
            } else {
                snapshot.meeting
            };
            self.apply_conversation(
                &Conversation {
                    meeting,
                    ..snapshot
                },
                &equivalent,
            )?;
        } else {
            self.apply_conversation(&snapshot, &equivalent)?;
        }
        drop(prior);
        self.db.execute(
            c"UPDATE conversationActionState SET isRemoved = 0 WHERE id = ? AND isRemoved <> 0",
            &id,
        )?;
        if members.len() != 0 {
            self.replace_membership(snapshot.id, members, equivalent)?;
        }
        Ok(())
    }

    fn has_conversation(&self, id: &[u8]) -> Result<bool, Error> {
        Ok(self
            .db
            .statement(
                c"SELECT 1 FROM conversation WHERE id = ?",
                &[Bind::Text(id)],
            )?
            .step()?
            .is_some())
    }

    pub(crate) fn may_restore_conversation(
        &self,
        id: &[u8],
        latest_root: Option<f64>,
    ) -> Result<bool, Error> {
        let mut query = self.db.statement(
            c"SELECT isRemoved, removedThrough FROM conversationActionState WHERE id = ?",
            &[Bind::Text(id)],
        )?;
        let Some(row) = query.step()? else {
            return Ok(true);
        };
        Ok(row.int(0) == 0
            || latest_root
                .zip(row.optional_real(1))
                .is_some_and(|(head, fence)| head > fence))
    }

    pub(crate) fn conversation_history_cutoff(&self, id: &[u8]) -> Result<Option<f64>, Error> {
        let mut query = self.db.statement(
            c"SELECT MAX(cutoff) FROM (
                SELECT historyClearedBefore AS cutoff FROM conversation WHERE id = ?1
                UNION ALL SELECT historyClearedBefore AS cutoff FROM conversationActionState WHERE id = ?1
            )", &[Bind::Text(id)],
        )?;
        Ok(query.step()?.and_then(|row| row.optional_real(0)))
    }

    fn apply_conversation(
        &self,
        incoming: &Conversation<'_>,
        equivalent: &impl Fn(&[u8], &[u8]) -> bool,
    ) -> Result<(), Error> {
        let mut snapshot = *incoming;
        let previous = self.conversation_history_cutoff(snapshot.id)?;
        snapshot.cleared_before = most_recent(snapshot.cleared_before, previous);
        if let Some(before) = snapshot.cleared_before {
            self.clear_conversation_history(snapshot.id, before)?;
        }

        let same = {
            let mut query = self.db.statement(c"SELECT kind, title, avatarURL, lastActivity, unreadCount, hasUnread,
                isMuted, notificationMuteUntil, notificationLevel, isThreaded, memberCount, repliesEnabled,
                hasUnreadThread, lastReadAt, markedUnreadAt, historyClearedBefore, latestMainMessageAt, meeting, id
                FROM conversation WHERE id = ?", &[Bind::Text(snapshot.id)])?;
            match query.step()? {
                Some(row) => snapshot.matches(row, equivalent)?,
                None => false,
            }
        };
        if !same {
            self.persist_conversation(&snapshot)?;
        }
        Ok(())
    }

    fn persist_conversation(&self, value: &Conversation<'_>) -> Result<(), Error> {
        self.db.execute(c"INSERT INTO conversation (
            id, kind, title, avatarURL, lastActivity, unreadCount, hasUnread, isMuted, notificationMuteUntil,
            notificationLevel, isThreaded, memberCount, repliesEnabled, hasUnreadThread, lastReadAt,
            markedUnreadAt, historyClearedBefore, latestMainMessageAt, meeting
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(id) DO UPDATE SET kind = excluded.kind, title = excluded.title, avatarURL = excluded.avatarURL,
            lastActivity = excluded.lastActivity, unreadCount = excluded.unreadCount, hasUnread = excluded.hasUnread,
            isMuted = excluded.isMuted, notificationMuteUntil = excluded.notificationMuteUntil,
            notificationLevel = excluded.notificationLevel, isThreaded = excluded.isThreaded,
            memberCount = excluded.memberCount, repliesEnabled = excluded.repliesEnabled,
            hasUnreadThread = excluded.hasUnreadThread, lastReadAt = excluded.lastReadAt,
            markedUnreadAt = excluded.markedUnreadAt, historyClearedBefore = excluded.historyClearedBefore,
            latestMainMessageAt = excluded.latestMainMessageAt, meeting = excluded.meeting",
            &[
                Bind::Text(value.id), Bind::Text(value.kind), value.title.map_or(Bind::Null, Bind::Text),
                value.avatar.map_or(Bind::Null, Bind::Text), value.last_activity.map_or(Bind::Null, Bind::Real),
                Bind::Int(value.unread_count), Bind::Int(i64::from(value.has_unread)), Bind::Int(i64::from(value.muted)),
                value.mute_until.map_or(Bind::Null, Bind::Real), Bind::Text(value.notification_level),
                Bind::Int(i64::from(value.threaded)), value.member_count.map_or(Bind::Null, Bind::Int),
                Bind::Int(i64::from(value.replies_enabled)), Bind::Int(i64::from(value.has_unread_thread)),
                value.last_read.map_or(Bind::Null, Bind::Real), value.marked_unread.map_or(Bind::Null, Bind::Real),
                value.cleared_before.map_or(Bind::Null, Bind::Real), value.latest_root.map_or(Bind::Null, Bind::Real),
                value.meeting.map_or(Bind::Null, Bind::Text),
            ],
        )?;
        Ok(())
    }

    pub fn replace_membership<'a>(
        &mut self,
        conversation: &[u8],
        members: impl Iterator<Item = Result<&'a [u8], Error>> + Clone,
        equivalent: impl Fn(&[u8], &[u8]) -> bool,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let id = [Bind::Text(conversation)];
        if !self.has_conversation(conversation)?
            && self
                .db
                .statement(
                    c"SELECT isRemoved FROM conversationActionState WHERE id = ?",
                    &id,
                )?
                .step()?
                .is_some_and(|row| row.int(0) != 0)
        {
            return Ok(());
        }
        if self.same_membership(conversation, members.clone(), equivalent)? {
            return Ok(());
        }
        self.db.execute(
            c"DELETE FROM conversationMember WHERE conversationID = ?",
            &id,
        )?;
        for (position, member) in members.enumerate() {
            self.db.execute(c"INSERT INTO conversationMember (conversationID, memberID, position) VALUES (?, ?, ?)",
                &[Bind::Text(conversation), Bind::Text(member?), Bind::Int(i64::try_from(position).map_err(|_| Error::Invalid)?)])?;
        }
        Ok(())
    }

    fn same_membership<'a>(
        &self,
        conversation: &[u8],
        members: impl Iterator<Item = Result<&'a [u8], Error>>,
        equivalent: impl Fn(&[u8], &[u8]) -> bool,
    ) -> Result<bool, Error> {
        let mut query = self.db.statement(
            c"SELECT memberID FROM conversationMember WHERE conversationID = ? ORDER BY position",
            &[Bind::Text(conversation)],
        )?;
        for member in members {
            let Some(mut row) = query.step()? else {
                return Ok(false);
            };
            let member = member?;
            if !row.text(0)?.is_some_and(|other| equivalent(other, member)) {
                return Ok(false);
            }
        }
        Ok(query.step()?.is_none())
    }

    fn clear_conversation_history(&self, id: &[u8], before: f64) -> Result<(), Error> {
        let cutoff = &[Bind::Text(id), Bind::Real(before)];
        self.db.execute(c"INSERT INTO conversationActionState (id, historyClearedBefore) VALUES (?, ?)
            ON CONFLICT(id) DO UPDATE SET historyClearedBefore =
                MAX(COALESCE(historyClearedBefore, excluded.historyClearedBefore), excluded.historyClearedBefore)
            WHERE historyClearedBefore IS NULL OR historyClearedBefore < excluded.historyClearedBefore", cutoff)?;
        self.db.execute(
            c"DELETE FROM message WHERE conversationID = ? AND createdAt <= ?",
            cutoff,
        )?;
        self.db.execute(c"DELETE FROM thread WHERE conversationID = ? AND NOT EXISTS (
            SELECT 1 FROM message WHERE message.conversationID = thread.conversationID AND message.threadID = thread.id
        )", &[Bind::Text(id)])?;
        Ok(())
    }

    pub fn remove_conversation(&mut self, id: &[u8], before: Option<f64>) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(c"INSERT INTO conversationActionState (id, isRemoved, removedThrough)
            VALUES (?1, 1, (SELECT MAX(cutoff) FROM (
                SELECT latestMainMessageAt AS cutoff FROM conversation WHERE id = ?1
                UNION ALL SELECT lastActivity AS cutoff FROM conversation WHERE id = ?1
                UNION ALL SELECT createdAt AS cutoff FROM message WHERE conversationID = ?1 AND isReply = 0
                UNION ALL SELECT historyClearedBefore AS cutoff FROM conversationActionState WHERE id = ?1
                UNION ALL SELECT removedThrough AS cutoff FROM conversationActionState WHERE id = ?1
                UNION ALL SELECT ?2 AS cutoff
            ))) ON CONFLICT(id) DO UPDATE SET isRemoved = 1, removedThrough = excluded.removedThrough",
            &[Bind::Text(id), before.map_or(Bind::Null, Bind::Real)])?;
        let bind = &[Bind::Text(id)];
        self.db
            .execute(c"DELETE FROM conversation WHERE id = ?", bind)?;
        if let Some(before) = before {
            self.clear_conversation_history(id, before)?;
        }
        for sql in [
            c"DELETE FROM typing WHERE conversationID = ?",
            c"DELETE FROM activityTyping WHERE conversationID = ?",
            c"DELETE FROM receiptAvailability WHERE conversationID = ?",
            c"DELETE FROM readReceipt WHERE conversationID = ?",
        ] {
            self.db.execute(sql, bind)?;
        }
        Ok(())
    }

    pub fn set_conversation_unread_mark(
        &mut self,
        id: &[u8],
        at: Option<f64>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"UPDATE conversation SET markedUnreadAt = ?1, hasUnread = CASE
            WHEN ?1 IS NOT NULL THEN 1
            WHEN markedUnreadAt IS NOT NULL AND unreadCount = 0
                AND lastReadAt >= latestMainMessageAt AND NOT EXISTS (
                    SELECT 1 FROM currentMessage AS message
                    WHERE message.conversationID = conversation.id AND message.isReply = 0
                        AND message.createdAt > conversation.lastReadAt
                        AND message.sender IS NOT (SELECT localMemberID FROM syncState WHERE id = 1)
                ) THEN 0
            ELSE hasUnread END WHERE id = ?2",
            &[at.map_or(Bind::Null, Bind::Real), Bind::Text(id)],
        )?;
        Ok(())
    }

    #[cfg(feature = "service-runtime")]
    pub(crate) fn extend_removal_watermark(&mut self, id: &[u8], at: f64) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"UPDATE conversationActionState SET removedThrough = COALESCE(MAX(removedThrough, ?2), ?2) WHERE id = ?1 AND isRemoved = 1",
            &[Bind::Text(id), Bind::Real(at)],
        )?;
        Ok(())
    }

    pub fn set_conversation_notifications(
        &mut self,
        id: &[u8],
        level: Option<&[u8]>,
        muted: Option<bool>,
        mute_until: Option<f64>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let until = mute_until.filter(|_| muted == Some(true));
        self.db.execute(
            c"UPDATE conversation SET notificationLevel = COALESCE(?1, notificationLevel),
            isMuted = COALESCE(?2, isMuted),
            notificationMuteUntil = CASE WHEN ?2 IS NULL THEN notificationMuteUntil ELSE ?3 END
            WHERE id = ?4",
            &[
                level.map_or(Bind::Null, Bind::Text),
                muted.map_or(Bind::Null, |value| Bind::Int(i64::from(value))),
                until.map_or(Bind::Null, Bind::Real),
                Bind::Text(id),
            ],
        )?;
        Ok(())
    }
}

impl Conversation<'_> {
    fn matches(
        &self,
        mut row: Row<'_>,
        equivalent: &impl Fn(&[u8], &[u8]) -> bool,
    ) -> Result<bool, Error> {
        let scalars_match = row.optional_real(3) == self.last_activity
            && row.int(4) == self.unread_count
            && (row.int(5) != 0) == self.has_unread
            && (row.int(6) != 0) == self.muted
            && row.optional_real(7) == self.mute_until
            && (row.int(9) != 0) == self.threaded
            && row.optional_int(10) == self.member_count
            && (row.int(11) != 0) == self.replies_enabled
            && (row.int(12) != 0) == self.has_unread_thread
            && row.optional_real(13) == self.last_read
            && row.optional_real(14) == self.marked_unread
            && row.optional_real(15) == self.cleared_before
            && row.optional_real(16) == self.latest_root;
        if !scalars_match {
            return Ok(false);
        }
        for (column, incoming) in [
            (0, Some(self.kind)),
            (1, self.title),
            (2, self.avatar),
            (8, Some(self.notification_level)),
            (17, self.meeting),
            (18, Some(self.id)),
        ] {
            match (row.text(column)?, incoming) {
                (Some(old), Some(new)) if equivalent(old, new) => {}
                (None, None) => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }
}

fn most_recent(first: Option<f64>, second: Option<f64>) -> Option<f64> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.max(second)),
        (first, second) => first.or(second),
    }
}
