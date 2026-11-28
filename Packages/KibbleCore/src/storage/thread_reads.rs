use super::{Bind, Error, Storage};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NotificationThread {
    pub reply_count: i64,
    pub last_activity: Option<f64>,
    pub followed: bool,
    pub read_position: Option<f64>,
    pub marked_unread_at: Option<f64>,
    pub unread_count: Option<i64>,
    pub unread: bool,
}

impl Storage<'_> {
    /// Reads one thread summary for a notification in the account snapshot.
    /// A stored thread state or at least one reply is needed for a summary.
    pub fn notification_thread(
        &self,
        conversation: &[u8],
        thread: &[u8],
        mut read_replier: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<Option<NotificationThread>, Error> {
        self.db.require_transaction()?;
        let address = [Bind::Text(conversation), Bind::Text(thread)];
        let mut stats = self.db.statement(
            c"
            SELECT COUNT(CASE WHEN isDeleted = 0 AND isReply = 1 THEN 1 END),
                   MAX(CASE WHEN isDeleted = 0 THEN createdAt END),
                   MAX(CASE WHEN isDeleted = 0 AND isReply = 1
                             AND sender IS NOT (SELECT localMemberID FROM syncState WHERE id = 1)
                            THEN createdAt END),
                   MAX(sender = (SELECT localMemberID FROM syncState WHERE id = 1)),
                   MAX(isReply)
            FROM currentMessage WHERE conversationID = ? AND threadID = ?
        ",
            &address,
        )?;
        let stats = stats.step()?.ok_or(Error::Codec)?;
        let mut server = self.db.statement(
            c"
            SELECT messageCount, unreadCount, readPosition, markedUnreadAt, isFollowed
            FROM thread WHERE conversationID = ? AND id = ?
        ",
            &address,
        )?;
        let server = server.step()?;
        if stats.int(4) == 0 && server.is_none() {
            return Ok(None);
        }

        let followed = server
            .as_ref()
            .and_then(|row| row.optional_int(4))
            .map_or_else(|| stats.int(3) != 0, |value| value != 0);
        let read_position = server.as_ref().and_then(|row| row.optional_real(2));
        let marked_unread_at = server.as_ref().and_then(|row| row.optional_real(3));
        let unread_count = server.as_ref().and_then(|row| row.optional_int(1));
        let unread = marked_unread_at.is_some()
            || unread_count.map_or_else(
                || {
                    followed
                        && stats
                            .optional_real(2)
                            .zip(read_position)
                            .is_some_and(|(reply, read)| {
                                // Compare the same reference-date precision as the Swift stored codec.
                                const REFERENCE_EPOCH: f64 = 978_307_200.0;
                                (reply - REFERENCE_EPOCH) > (read - REFERENCE_EPOCH)
                            })
                },
                |count| count > 0,
            );

        let mut repliers = self.db.statement(
            c"
            SELECT sender FROM currentMessage
            WHERE conversationID = ? AND threadID = ? AND isReply = 1 AND isDeleted = 0
            GROUP BY sender ORDER BY MAX(createdAt) DESC, sender ASC LIMIT 3
        ",
            &address,
        )?;
        while let Some(mut row) = repliers.step()? {
            read_replier(row.text(0)?.ok_or(Error::Codec)?)?;
        }
        Ok(Some(NotificationThread {
            reply_count: (1 + stats.int(0))
                .max(server.and_then(|row| row.optional_int(0)).unwrap_or(0)),
            last_activity: stats.optional_real(1),
            followed,
            read_position,
            marked_unread_at,
            unread_count,
            unread,
        }))
    }
}
