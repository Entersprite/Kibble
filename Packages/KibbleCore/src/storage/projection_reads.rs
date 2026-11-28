use super::{Bind, ColumnValue, Error, Storage, sqlite::Row};
use core::ffi::CStr;

pub const NOTIFICATION_MEMBER_LIMIT: usize = 16;

pub struct CallBefore<'a> {
    pub time: f64,
    pub message: &'a [u8],
}

/// Queries over one account's canonical projection.
pub enum ProjectionQuery<'a> {
    Conversations,
    Conversation(&'a [u8]),
    Membership(Option<&'a [u8]>),
    Message(&'a [u8]),
    #[cfg(feature = "service-host")]
    RawMessage(&'a [u8]),
    #[cfg(feature = "service-host")]
    MessageReactions(&'a [u8]),
    MessageLocation(&'a [u8]),
    RecentHistory {
        conversation: &'a [u8],
        limit: i64,
    },
    Members,
    #[cfg(feature = "service-runtime")]
    PresenceMembers,
    #[cfg(feature = "service-runtime")]
    CallRecipients(&'a [u8]),
    NotificationMembers(&'a [&'a [u8]]),
    LocalMember,
    ConnectionState,
    #[cfg(feature = "service-host")]
    Availability,
    ResourceStatuses,
    Pins(&'a [u8]),
    CallHistory {
        conversation: Option<&'a [u8]>,
        before: Option<CallBefore<'a>>,
        limit: i64,
    },
}

pub(crate) enum Bindings<'a> {
    None,
    Id(&'a [u8]),
    History(&'a [u8], i64),
    MemberIds(&'a [&'a [u8]]),
    Calls(Option<&'a [u8]>, Option<CallBefore<'a>>, i64),
}

macro_rules! call_history_sql {
    ($scope:literal, $before:literal) => {{
        const SQL: &CStr = match CStr::from_bytes_with_nul(
            concat!(
                "SELECT message.* FROM currentMessage AS message
             WHERE callStatus IS NOT NULL AND isDeleted = 0
               AND NOT EXISTS (SELECT 1 FROM messageDelivery WHERE messageID = message.id)",
                $scope,
                $before,
                " ORDER BY createdAt DESC, id DESC LIMIT ?4\0"
            )
            .as_bytes(),
        ) {
            Ok(sql) => sql,
            Err(_) => panic!("invalid call history SQL literal"),
        };
        SQL
    }};
}

impl<'a> ProjectionQuery<'a> {
    /// Returns fixed SQL and its bound arguments.
    pub(crate) fn plan(self) -> Result<(&'static CStr, Bindings<'a>), Error> {
        Ok(match self {
            Self::Conversations => (
                c"SELECT * FROM conversation ORDER BY lastActivity DESC, id ASC",
                Bindings::None,
            ),
            Self::Conversation(id) => {
                (c"SELECT * FROM conversation WHERE id = ?", Bindings::Id(id))
            }
            Self::Membership(None) => (
                c"SELECT * FROM conversationMember ORDER BY position ASC",
                Bindings::None,
            ),
            Self::Membership(Some(id)) => (
                c"SELECT * FROM conversationMember WHERE conversationID = ? ORDER BY position ASC",
                Bindings::Id(id),
            ),
            Self::Message(id) => (
                c"SELECT * FROM currentMessage WHERE id = ? LIMIT 1",
                Bindings::Id(id),
            ),
            #[cfg(feature = "service-host")]
            Self::RawMessage(id) => (c"SELECT * FROM message WHERE id = ?", Bindings::Id(id)),
            #[cfg(feature = "service-host")]
            Self::MessageReactions(id) => (
                c"SELECT reactions FROM message WHERE id = ?",
                Bindings::Id(id),
            ),
            Self::MessageLocation(id) => (
                c"SELECT conversationID FROM message WHERE id = ?",
                Bindings::Id(id),
            ),
            Self::RecentHistory {
                conversation,
                limit,
            } => (
                c"SELECT * FROM currentMessage WHERE conversationID = ?
                   ORDER BY createdAt DESC, id DESC LIMIT ?",
                Bindings::History(conversation, limit.clamp(1, 200)),
            ),
            Self::Members => (c"SELECT * FROM member ORDER BY id ASC", Bindings::None),
            #[cfg(feature = "service-runtime")]
            Self::PresenceMembers => (
                c"SELECT id, presence, doNotDisturbUntil, status,
                  (id IN (SELECT memberID FROM conversationMember) OR
                   id = (SELECT localMemberID FROM syncState WHERE id = 1)) AS directory
                  FROM member WHERE kind = 'human' ORDER BY id",
                Bindings::None,
            ),
            #[cfg(feature = "service-runtime")]
            Self::CallRecipients(own) => (
                c"SELECT c.id AS conversationID, peer.id AS memberID,
                         COALESCE(NULLIF(peer.displayName, ''), NULLIF(peer.email, '')) AS displayName
                  FROM conversation AS c
                  JOIN conversationMember AS own ON own.conversationID = c.id AND own.memberID = ?1
                  JOIN conversationMember AS other ON other.conversationID = c.id AND other.memberID <> ?1
                  JOIN member AS peer ON peer.id = other.memberID AND peer.kind = 'human'
                  WHERE c.kind = 'directMessage' AND substr(c.id, 1, 3) = 'dm/'
                    AND (NULLIF(peer.displayName, '') IS NOT NULL OR NULLIF(peer.email, '') IS NOT NULL)
                    AND (SELECT count(*) FROM conversationMember WHERE conversationID = c.id) = 2
                  ORDER BY c.id ASC",
                Bindings::Id(own),
            ),
            Self::NotificationMembers(ids) if ids.len() <= NOTIFICATION_MEMBER_LIMIT => (
                c"SELECT * FROM member WHERE id IN (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                   ORDER BY id ASC",
                Bindings::MemberIds(ids),
            ),
            Self::LocalMember => (
                c"SELECT localMemberID FROM syncState WHERE id = 1",
                Bindings::None,
            ),
            Self::ConnectionState => (
                c"SELECT connectionState FROM syncState WHERE id = 1",
                Bindings::None,
            ),
            #[cfg(feature = "service-host")]
            Self::Availability => (
                c"SELECT availability FROM syncState WHERE id = 1 AND availability IS NOT NULL",
                Bindings::None,
            ),
            Self::ResourceStatuses => (
                c"SELECT value FROM resourceSync ORDER BY key",
                Bindings::None,
            ),
            Self::Pins(id) => (
                c"SELECT value FROM messagePins WHERE conversationID = ?",
                Bindings::Id(id),
            ),
            Self::CallHistory {
                conversation,
                before,
                limit,
            } => {
                if !(1..=100).contains(&limit)
                    || before.as_ref().is_some_and(|position| {
                        !(-62_135_596_800.0..=253_402_300_799.0).contains(&position.time)
                            || position.message.is_empty()
                            || position.message.len() > 8192
                    })
                {
                    return Err(Error::Invalid);
                }
                let sql = match (conversation.is_some(), before.is_some()) {
                    (false, false) => call_history_sql!("", ""),
                    (true, false) => call_history_sql!(" AND conversationID = ?1", ""),
                    (false, true) => call_history_sql!(
                        "",
                        " AND (createdAt < ?2 OR (createdAt = ?2 AND id < ?3))"
                    ),
                    (true, true) => call_history_sql!(
                        " AND conversationID = ?1",
                        " AND (createdAt < ?2 OR (createdAt = ?2 AND id < ?3))"
                    ),
                };
                (sql, Bindings::Calls(conversation, before, limit + 1))
            }
            Self::NotificationMembers(_) => return Err(Error::Invalid),
        })
    }
}

/// One SQLite row, including the original cell types used by the stored codec.
pub struct ProjectionRow<'statement>(pub(super) Row<'statement>);

impl ProjectionRow<'_> {
    pub fn visit(
        &mut self,
        column: impl FnMut(&[u8], ColumnValue<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.0.visit_columns(column)
    }
}

impl Storage<'_> {
    /// Reads within the account transaction. History uses the current epoch,
    /// including the retained delivery rows exposed by the currentMessage view.
    /// The bounded history rows are delivered newest-first.
    pub fn read_projection(
        &self,
        query: ProjectionQuery<'_>,
        mut read: impl FnMut(ProjectionRow<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let (sql, bindings) = query.plan()?;
        let mut rows = match bindings {
            Bindings::None => self.db.statement(sql, &[])?,
            Bindings::Id(id) => self.db.statement(sql, &[Bind::Text(id)])?,
            Bindings::History(id, limit) => self
                .db
                .statement(sql, &[Bind::Text(id), Bind::Int(limit)])?,
            Bindings::MemberIds(ids) => {
                let mut args = [const { Bind::Null }; NOTIFICATION_MEMBER_LIMIT];
                for (arg, id) in args.iter_mut().zip(ids) {
                    *arg = Bind::Text(id);
                }
                self.db.statement(sql, &args)?
            }
            Bindings::Calls(conversation, before, limit) => self.db.statement(
                sql,
                &[
                    conversation.map_or(Bind::Null, Bind::Text),
                    before
                        .as_ref()
                        .map_or(Bind::Null, |position| Bind::Real(position.time)),
                    before.map_or(Bind::Null, |position| Bind::Text(position.message)),
                    Bind::Int(limit),
                ],
            )?,
        };
        while let Some(row) = rows.step()? {
            read(ProjectionRow(row))?;
        }
        Ok(())
    }
}
