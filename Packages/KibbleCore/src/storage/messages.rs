use super::{Bind, Error, Storage};

/// Identifies an authoritative message at its original creation position.
pub struct MessageIdentity<'a> {
    pub id: &'a [u8],
    pub conversation: &'a [u8],
    pub local_id: Option<&'a [u8]>,
    pub created_at: f64,
}

/// Text columns use the established account database representations.
pub struct MessageRow<'a> {
    pub identity: MessageIdentity<'a>,
    pub thread: &'a [u8],
    pub sender: &'a [u8],
    pub text: &'a [u8],
    pub reactions: &'a [u8],
    pub attachments: &'a [u8],
    pub mentions: &'a [u8],
    pub links: &'a [u8],
    pub cards: &'a [u8],
    pub call_status: Option<&'a [u8]>,
    pub call_metadata: Option<&'a [u8]>,
    pub content: Option<&'a [u8]>,
    pub activity: Option<&'a [u8]>,
    pub edited_at: Option<f64>,
    pub deleted: bool,
    pub reply: bool,
}

impl Storage<'_> {
    pub(crate) fn cleared_history(&self, message: &MessageIdentity<'_>) -> Result<bool, Error> {
        let mut cutoff = self.db.statement(
            c"SELECT historyClearedBefore FROM conversationActionState WHERE id = ?",
            &[Bind::Text(message.conversation)],
        )?;
        Ok(cutoff
            .step()?
            .and_then(|row| row.optional_real(0))
            .is_some_and(|through| message.created_at <= through))
    }

    /// Retires a pending delivery before replacing the provider echo. The host
    /// then compares the typed record against the surviving row in this transaction.
    pub fn prepare_message(&mut self, message: &MessageIdentity<'_>) -> Result<bool, Error> {
        self.db.require_transaction()?;
        if self.cleared_history(message)? {
            return Ok(false);
        }
        self.db.execute(
            c"DELETE FROM messageDelivery WHERE messageID = ?",
            &[Bind::Text(message.id)],
        )?;
        if let Some(local_id) = message.local_id {
            self.db.execute(
                c"DELETE FROM message WHERE localID = ? AND id <> ?",
                &[Bind::Text(local_id), Bind::Text(message.id)],
            )?;
        }
        Ok(true)
    }

    /// Persists an authoritative row after `prepare_message` admitted it in
    /// this transaction and the codec determined that its values changed.
    pub fn persist_message(&mut self, message: &MessageRow<'_>) -> Result<(), Error> {
        self.db.require_transaction()?;
        let identity = &message.identity;
        self.db.execute(
            c"INSERT INTO message (
                  id, conversationID, threadID, sender, text, createdAt, editedAt, isDeleted, reactions,
                  attachments, localID, mentions, links, cards, isReply, callStatus, callMetadata, content, activity
              ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
              ON CONFLICT(id) DO UPDATE SET
                  conversationID = excluded.conversationID, threadID = excluded.threadID, sender = excluded.sender,
                  text = excluded.text, createdAt = excluded.createdAt, editedAt = excluded.editedAt,
                  isDeleted = excluded.isDeleted, reactions = excluded.reactions, attachments = excluded.attachments,
                  localID = excluded.localID, mentions = excluded.mentions, links = excluded.links,
                  cards = excluded.cards, isReply = excluded.isReply, callStatus = excluded.callStatus,
                  callMetadata = excluded.callMetadata, content = excluded.content, activity = excluded.activity",
            &[
                Bind::Text(identity.id), Bind::Text(identity.conversation), Bind::Text(message.thread),
                Bind::Text(message.sender), Bind::Text(message.text), Bind::Real(identity.created_at),
                message.edited_at.map_or(Bind::Null, Bind::Real), Bind::Int(i64::from(message.deleted)),
                Bind::Text(message.reactions), Bind::Text(message.attachments),
                identity.local_id.map_or(Bind::Null, Bind::Text), Bind::Text(message.mentions),
                Bind::Text(message.links), Bind::Text(message.cards), Bind::Int(i64::from(message.reply)),
                message.call_status.map_or(Bind::Null, Bind::Text),
                message.call_metadata.map_or(Bind::Null, Bind::Text),
                message.content.map_or(Bind::Null, Bind::Text), message.activity.map_or(Bind::Null, Bind::Text),
            ],
        )?;
        self.verify_message_history(identity.id)
    }

    pub fn verify_message_history(&mut self, id: &[u8]) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"UPDATE message SET replicaHistoryEpoch = (SELECT epoch FROM replicaHistory WHERE id = 1)
              WHERE id = ? AND replicaHistoryEpoch <> (SELECT epoch FROM replicaHistory WHERE id = 1)",
            &[Bind::Text(id)],
        )?;
        Ok(())
    }

    pub fn advance_message_activity(&mut self, message: &MessageIdentity<'_>) -> Result<(), Error> {
        self.db.require_transaction()?;
        if !self.cleared_history(message)? {
            self.db.execute(
                c"UPDATE conversation SET lastActivity = ?1
                  WHERE id = ?2 AND (lastActivity IS NULL OR lastActivity < ?1)",
                &[
                    Bind::Real(message.created_at),
                    Bind::Text(message.conversation),
                ],
            )?;
        }
        Ok(())
    }

    pub fn tombstone_message(&mut self, id: &[u8]) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"UPDATE message SET isDeleted = 1, text = '', mentions = '[]', reactions = '[]',
                                 links = '[]', cards = '[]', callStatus = NULL,
                                 callMetadata = NULL, content = NULL, activity = NULL
              WHERE id = ? AND (isDeleted <> 1 OR text <> '' OR mentions <> '[]'
                  OR reactions <> '[]' OR links <> '[]' OR cards <> '[]' OR callStatus IS NOT NULL
                  OR callMetadata IS NOT NULL OR content IS NOT NULL OR activity IS NOT NULL)",
            &[Bind::Text(id)],
        )?;
        self.verify_message_history(id)
    }

    pub fn set_reactions(&mut self, id: &[u8], reactions: &[u8]) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"UPDATE message SET reactions = ? WHERE id = ?",
            &[Bind::Text(reactions), Bind::Text(id)],
        )?;
        Ok(())
    }

    pub fn invalidate_pins(&mut self, conversation: &[u8]) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"INSERT INTO messagePinRevision(conversationID, revision)
              SELECT ?1, 1 WHERE EXISTS (SELECT 1 FROM conversation WHERE id = ?1)
              ON CONFLICT(conversationID) DO UPDATE SET revision =
                  CASE WHEN revision = 9223372036854775807 THEN 0 ELSE revision + 1 END",
            &[Bind::Text(conversation)],
        )?;
        Ok(())
    }

    pub fn set_read_state(
        &mut self,
        conversation: &[u8],
        at: f64,
        unread: i64,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"UPDATE conversation SET unreadCount = ?1, lastReadAt = ?2,
                  hasUnread = CASE
                      WHEN markedUnreadAt IS NOT NULL OR lastReadAt > ?2 OR ?1 > 0 THEN 1
                      WHEN hasUnread = 1 AND latestMainMessageAt > ?2 THEN 1
                      ELSE 0 END
              WHERE id = ?3",
            &[Bind::Int(unread), Bind::Real(at), Bind::Text(conversation)],
        )?;
        Ok(())
    }

    pub fn mark_unread(
        &mut self,
        conversation: &[u8],
        sender: &[u8],
        at: f64,
        equivalent_id: impl FnOnce(&[u8], &[u8]) -> bool,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        {
            let mut select = self
                .db
                .statement(c"SELECT localMemberID FROM syncState WHERE id = 1", &[])?;
            if let Some(mut row) = select.step()? {
                if row
                    .text(0)?
                    .is_some_and(|local| local == sender || equivalent_id(local, sender))
                {
                    return Ok(());
                }
            }
        }
        self.db.execute(
            c"UPDATE conversation
              SET hasUnread = 1, latestMainMessageAt = MAX(COALESCE(latestMainMessageAt, ?2), ?2)
              WHERE id = ?1 AND (lastReadAt IS NULL OR lastReadAt < ?2)",
            &[Bind::Text(conversation), Bind::Real(at)],
        )?;
        Ok(())
    }
}
