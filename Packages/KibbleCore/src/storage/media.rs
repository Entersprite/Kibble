use super::{Bind, Error, ProjectionRow, Storage};
use core::ffi::CStr;

pub enum MediaOrigin<'a> {
    Message {
        conversation: &'a [u8],
        id: &'a [u8],
    },
    PinnedMessage {
        conversation: &'a [u8],
        id: &'a [u8],
    },
    Member(&'a [u8]),
    Conversation(&'a [u8]),
}

pub struct MediaFacts<'a> {
    pub origin: MediaOrigin<'a>,
    pub canonical: bool,
    pub created_at: f64,
    pub expiry: f64,
    pub touched_at: f64,
}

pub struct MediaCandidate<'a> {
    pub key: &'a [u8],
    pub value: &'a [u8],
    pub new_version: &'a [u8],
    /// Present for a remote image, with empty bytes when its URL has no scheme.
    pub remote_image_scheme: Option<&'a [u8]>,
}

struct OriginColumns<'a> {
    kind: &'static [u8],
    id: &'a [u8],
    conversation: &'a [u8],
    message: Option<&'a [u8]>,
    member: Option<&'a [u8]>,
}

impl MediaOrigin<'_> {
    fn columns(&self) -> OriginColumns<'_> {
        let (kind, id, conversation, message, member): (&[u8], _, _, _, _) = match *self {
            Self::Message { conversation, id } => (b"message", id, conversation, Some(id), None),
            Self::PinnedMessage { conversation, id } => {
                (b"pinMessage", id, conversation, None, None)
            }
            Self::Member(id) => (b"member", id, &[][..], None, Some(id)),
            Self::Conversation(id) => (b"conversation", id, id, None, None),
        };
        OriginColumns {
            kind,
            id,
            conversation,
            message,
            member,
        }
    }
}

#[derive(Clone, Copy)]
pub enum MediaTable {
    Message,
    Member,
    Conversation,
}

impl MediaTable {
    pub(crate) fn row_sql(self) -> &'static CStr {
        match self {
            Self::Message => {
                c"SELECT conversationID, attachments, reactions, links, cards, content, createdAt
                FROM message WHERE id = ? AND isDeleted = 0"
            }
            Self::Member => c"SELECT avatarURL, status FROM member WHERE id = ?",
            Self::Conversation => c"SELECT avatarURL FROM conversation WHERE id = ?",
        }
    }

    pub(crate) fn ids_sql(self) -> &'static CStr {
        match self {
            Self::Message => c"SELECT id FROM message",
            Self::Member => c"SELECT id FROM member",
            Self::Conversation => c"SELECT id FROM conversation",
        }
    }

    #[cfg(feature = "service-host")]
    fn ids_page_sql(self, after: bool) -> &'static CStr {
        match (self, after) {
            (Self::Message, false) => c"SELECT id FROM message ORDER BY id LIMIT ?",
            (Self::Member, false) => c"SELECT id FROM member ORDER BY id LIMIT ?",
            (Self::Conversation, false) => c"SELECT id FROM conversation ORDER BY id LIMIT ?",
            (Self::Message, true) => c"SELECT id FROM message WHERE id > ?2 ORDER BY id LIMIT ?1",
            (Self::Member, true) => c"SELECT id FROM member WHERE id > ?2 ORDER BY id LIMIT ?1",
            (Self::Conversation, true) => {
                c"SELECT id FROM conversation WHERE id > ?2 ORDER BY id LIMIT ?1"
            }
        }
    }
}

pub enum MediaProjection<'a> {
    Row {
        table: MediaTable,
        id: &'a [u8],
    },
    Ids(MediaTable),
    #[cfg(feature = "service-host")]
    IdPage {
        table: MediaTable,
        after: Option<&'a [u8]>,
        limit: i64,
    },
    VisibleSources {
        key: &'a [u8],
        now: f64,
    },
}

#[derive(Clone, Copy)]
pub enum MediaVisibility {
    Sources,
    CurrentSource,
}

macro_rules! visibility_sql {
    ($select:literal, $suffix:literal) => {{
        const SQL: &CStr = match CStr::from_bytes_with_nul(concat!(
            $select,
            " FROM serviceMediaReference AS media
              LEFT JOIN conversation ON conversation.id = media.conversationID
              LEFT JOIN message ON message.id = COALESCE(media.messageID,
                CASE WHEN media.originKind = 'pinMessage' THEN media.originID END)
              LEFT JOIN member ON member.id = media.memberID
              LEFT JOIN conversationActionState AS action ON action.id = media.conversationID
              WHERE media.expiresAt > ? AND (
                (media.originKind = 'member' AND (media.memberID IS NULL OR member.id IS NOT NULL))
                OR (media.originKind = 'pinMessage'
                  AND conversation.id IS NOT NULL AND COALESCE(action.isRemoved, 0) = 0
                  AND (message.id IS NULL OR
                    (message.conversationID = media.conversationID AND message.isDeleted = 0))
                  AND (action.historyClearedBefore IS NULL OR media.createdAt > action.historyClearedBefore))
                OR (media.originKind IN ('message', 'conversation')
                  AND (conversation.id IS NOT NULL OR media.canonical = 0)
                  AND COALESCE(action.isRemoved, 0) = 0
                  AND (media.messageID IS NULL OR (message.id IS NOT NULL AND message.isDeleted = 0))
                  AND (media.originKind = 'conversation' OR action.historyClearedBefore IS NULL
                    OR media.createdAt > action.historyClearedBefore))
              ) AND media.sourceKey = ? ",
            $suffix, "\0"
        ).as_bytes()) {
            Ok(sql) => sql,
            Err(_) => panic!("invalid media visibility SQL literal"),
        };
        SQL
    }};
}

impl MediaVisibility {
    pub(crate) fn sql(self) -> &'static CStr {
        match self {
            Self::Sources => visibility_sql!(
                "SELECT media.*",
                "ORDER BY media.touchedAt DESC, media.originID LIMIT 64"
            ),
            Self::CurrentSource => visibility_sql!(
                "SELECT EXISTS (SELECT 1",
                "AND media.originKind = ? AND media.originID = ? AND media.conversationID = ? AND media.version = ?)"
            ),
        }
    }
}

const MAX_KEY_BYTES: usize = 32 * 1024;
const MAX_VALUE_BYTES: usize = 64 * 1024;

impl Storage<'_> {
    /// Reads codec input rows, migration addresses, or visible source rows inside the account transaction.
    pub fn read_media(
        &self,
        query: MediaProjection<'_>,
        mut read: impl FnMut(ProjectionRow<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let mut rows = match query {
            MediaProjection::Row { table, id } => {
                self.db.statement(table.row_sql(), &[Bind::Text(id)])?
            }
            MediaProjection::Ids(table) => self.db.statement(table.ids_sql(), &[])?,
            #[cfg(feature = "service-host")]
            MediaProjection::IdPage {
                table,
                after,
                limit,
            } => {
                let limit = Bind::Int(limit.clamp(1, 1024));
                match after {
                    Some(id) => self
                        .db
                        .statement(table.ids_page_sql(true), &[limit, Bind::Text(id)])?,
                    None => self.db.statement(table.ids_page_sql(false), &[limit])?,
                }
            }
            MediaProjection::VisibleSources { key, now } => {
                if key.len() > MAX_KEY_BYTES {
                    return Err(Error::Invalid);
                }
                self.db.statement(
                    MediaVisibility::Sources.sql(),
                    &[Bind::Real(now), Bind::Blob(key)],
                )?
            }
        };
        while let Some(row) = rows.step()? {
            read(ProjectionRow(row))?;
        }
        Ok(())
    }

    pub fn is_current_media_source(
        &self,
        key: &[u8],
        origin: &MediaOrigin<'_>,
        version: &[u8],
        now: f64,
    ) -> Result<bool, Error> {
        let origin = origin.columns();
        Ok(self
            .db
            .statement(
                MediaVisibility::CurrentSource.sql(),
                &[
                    Bind::Real(now),
                    Bind::Blob(key),
                    Bind::Text(origin.kind),
                    Bind::Text(origin.id),
                    Bind::Text(origin.conversation),
                    Bind::Text(version),
                ],
            )?
            .step()?
            .is_some_and(|row| row.int(0) != 0))
    }

    pub fn has_media_origin(&self, table: MediaTable, id: &[u8]) -> Result<bool, Error> {
        let sql = match table {
            MediaTable::Message => c"SELECT 1 FROM message WHERE id = ?",
            MediaTable::Member => c"SELECT 1 FROM member WHERE id = ?",
            MediaTable::Conversation => c"SELECT 1 FROM conversation WHERE id = ?",
        };
        Ok(self.db.statement(sql, &[Bind::Text(id)])?.step()?.is_some())
    }

    /// Replaces one origin, retaining a source version only when both its key and bytes match.
    /// The transaction owner must roll back on error. Candidates arrive in the order to be inserted.
    pub fn replace_media_sources<'a>(
        &mut self,
        facts: &MediaFacts<'_>,
        candidates: impl ExactSizeIterator<Item = Result<MediaCandidate<'a>, Error>>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let origin = facts.origin.columns();
        if candidates.len() == 0 {
            return self.delete_media_origin(origin.kind, origin.id);
        }

        // Stage only this replacement so versions can be joined before old rows are retired.
        // Empty replacements skip staging, which is the normal case for plain chat messages.
        self.db.execute(
            c"CREATE TEMP TABLE IF NOT EXISTS kibbleMediaReplacement (
            sourceKey BLOB PRIMARY KEY NOT NULL, value BLOB NOT NULL, version TEXT NOT NULL
        )",
            &[],
        )?;
        self.db
            .execute(c"DELETE FROM temp.kibbleMediaReplacement", &[])?;
        for candidate in candidates {
            let candidate = candidate?;
            if candidate.key.len() > MAX_KEY_BYTES
                || candidate.value.len() > MAX_VALUE_BYTES
                || candidate
                    .remote_image_scheme
                    .is_some_and(|scheme| !scheme.eq_ignore_ascii_case(b"https"))
            {
                continue;
            }
            self.db.execute(
                c"
                INSERT INTO temp.kibbleMediaReplacement(sourceKey, value, version)
                VALUES (?1, ?2, COALESCE((SELECT version FROM serviceMediaReference
                    WHERE originKind = ?3 AND originID = ?4 AND sourceKey = ?1 AND value = ?2
                    ORDER BY rowid DESC LIMIT 1), ?5))
            ",
                &[
                    Bind::Blob(candidate.key),
                    Bind::Blob(candidate.value),
                    Bind::Text(origin.kind),
                    Bind::Text(origin.id),
                    Bind::Text(candidate.new_version),
                ],
            )?;
        }
        self.delete_media_origin(origin.kind, origin.id)?;
        self.db.execute(
            c"
            INSERT INTO serviceMediaReference
                (sourceKey, originKind, originID, conversationID, canonical, messageID, memberID,
                 value, version, createdAt, expiresAt, touchedAt)
            SELECT sourceKey, ?, ?, ?, ?, ?, ?, value, version, ?, ?, ?
            FROM temp.kibbleMediaReplacement ORDER BY rowid
        ",
            &[
                Bind::Text(origin.kind),
                Bind::Text(origin.id),
                Bind::Text(origin.conversation),
                Bind::Int(i64::from(facts.canonical)),
                origin
                    .message
                    .filter(|_| facts.canonical)
                    .map_or(Bind::Null, Bind::Text),
                origin
                    .member
                    .filter(|_| facts.canonical)
                    .map_or(Bind::Null, Bind::Text),
                Bind::Real(facts.created_at),
                Bind::Real(facts.expiry),
                Bind::Real(facts.touched_at),
            ],
        )?;
        self.db
            .execute(c"DELETE FROM temp.kibbleMediaReplacement", &[])?;
        Ok(())
    }

    fn delete_media_origin(&self, kind: &[u8], id: &[u8]) -> Result<(), Error> {
        self.db.execute(
            c"DELETE FROM serviceMediaReference WHERE originKind = ? AND originID = ?",
            &[Bind::Text(kind), Bind::Text(id)],
        )?;
        Ok(())
    }

    pub fn remove_message_media(&mut self, id: &[u8], pinned: bool) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.delete_media_origin(if pinned { b"pinMessage" } else { b"message" }, id)
    }

    pub fn prune_orphan_media(&mut self) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(c"DELETE FROM serviceMediaReference
            WHERE originKind IN ('message', 'pinMessage', 'conversation') AND NOT EXISTS (
                SELECT 1 FROM conversation WHERE conversation.id = serviceMediaReference.conversationID
            )", &[])?;
        Ok(())
    }

    pub fn clear_message_media(&mut self) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"DELETE FROM serviceMediaReference WHERE originKind = 'message'",
            &[],
        )?;
        Ok(())
    }

    pub fn clear_message_media_for<'a>(
        &mut self,
        conversations: impl ExactSizeIterator<Item = Result<&'a [u8], Error>>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute_text_list(c"DELETE FROM serviceMediaReference WHERE originKind = 'message' AND conversationID IN (",
            c")", &[], conversations)
    }

    pub fn remove_conversation_media(&mut self, conversation: &[u8]) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"DELETE FROM serviceMediaReference WHERE conversationID = ?",
            &[Bind::Text(conversation)],
        )?;
        Ok(())
    }

    pub fn retain_pin_media<'a>(
        &mut self,
        conversation: &[u8],
        ids: impl ExactSizeIterator<Item = Result<&'a [u8], Error>>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute_text_list(
            c"DELETE FROM serviceMediaReference
            WHERE originKind = 'pinMessage' AND conversationID = ? AND originID NOT IN (",
            c")",
            &[Bind::Text(conversation)],
            ids,
        )
    }

    pub fn trim_media_catalog(&mut self) -> Result<(), Error> {
        const MAX_ENTRIES: i64 = 50_000;
        self.db.require_transaction()?;
        let count = self
            .db
            .statement(
                c"SELECT entryCount FROM serviceMediaMetadata WHERE id = 1",
                &[],
            )?
            .step()?
            .map_or(0, |row| row.int(0));
        if count > MAX_ENTRIES {
            self.db.execute(
                c"DELETE FROM serviceMediaReference WHERE rowid IN (
                SELECT rowid FROM serviceMediaReference ORDER BY touchedAt ASC, rowid ASC LIMIT ?
            )",
                &[Bind::Int(count - MAX_ENTRIES)],
            )?;
        }
        Ok(())
    }
}
