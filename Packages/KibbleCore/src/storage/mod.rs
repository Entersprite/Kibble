//! Durable service storage in the existing SQLite schema. Embedded hosts may
//! supply a connection and transaction. Rust hosts can use `Database` with
//! the `storage-host` feature.

mod activity;
mod conversations;
#[cfg(feature = "storage-host")]
mod database;
mod journal;
mod links;
mod media;
mod members;
mod messages;
mod notifications;
mod policy;
mod projection;
mod projection_reads;
mod projection_schema;
mod provider;
mod registry;
mod registry_schema;
mod schema;
mod sqlite;
#[cfg(test)]
mod tests;
mod thread_reads;
mod uploads;

pub use activity::{ReceiptPosition, ScopedTyping, ThreadChange};
pub use conversations::{Conversation, ConversationWrite};
use core::ffi::c_void;
#[cfg(feature = "storage-host")]
pub use database::Database;
pub use journal::JournalPage;
pub use links::RegistryLink;
pub use media::{
    MediaCandidate, MediaFacts, MediaOrigin, MediaProjection, MediaTable, MediaVisibility,
};
pub use members::{Member, MemberClaim};
pub use messages::{MessageIdentity, MessageRow};
pub use notifications::{Notification, NotificationPage};
pub use policy::RegistryPolicy;
pub use projection::ProjectionState;
#[cfg(feature = "storage-ffi")]
pub(crate) use projection_reads::Bindings as ProjectionBindings;
pub use projection_reads::{CallBefore, NOTIFICATION_MEMBER_LIMIT, ProjectionQuery, ProjectionRow};
pub use provider::{MessageVersion, ProviderBatch, accepts_message_version};
pub use registry::RegistryAccount;
pub use registry_schema::{LegacyLinkCodec, LegacyLinkFields};
pub use schema::AccountDatabaseInitialization;
pub use sqlite::ColumnValue;
use sqlite::{Bind, Connection};
pub use thread_reads::NotificationThread;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Sqlite(i32),
    Conflict,
    Unknown,
    Expired,
    Invalid,
    Overloaded,
    Codec,
    ResynchronizationRequired,
    NotAuthorized,
    StaleAccount,
    FrameTooLarge,
    HistoryUnavailable,
    HistoryExhausted,
    PinSnapshotTooLarge,
    IncompatibleVersion,
    RevisionConflict,
}

impl From<i32> for Error {
    fn from(code: i32) -> Self {
        Self::Sqlite(code)
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Limits {
    pub maximum_age: f64,
    pub journal_bytes: i64,
    pub operation_count: i64,
    pub operation_bytes: i64,
    pub legacy_operation_count: i64,
}

pub enum OperationBirth {
    Legacy,
    Timed(f64),
    Invalid,
}

pub struct Reservation<'a> {
    pub id: &'a [u8],
    pub intent: &'a [u8],
    pub accepted: &'a [u8],
    pub birth: OperationBirth,
}

pub struct Recovery<'a> {
    pub id: &'a [u8],
    pub unknown: &'a [u8],
}

pub trait RecoveryCodec {
    /// Validates the stored record and provides replacement bytes for a dispatch
    /// interrupted by shutdown. The existing store codec owns the wire shape.
    fn recover(&mut self, stored: &[u8]) -> Result<Option<Recovery<'_>>, Error>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Completion {
    Stored,
    /// The uncertainty marker was written. Commit it before reporting failure.
    Uncertain,
}

pub struct Storage<'host> {
    db: Connection<'host>,
}

impl Storage<'_> {
    /// Borrow a live SQLite connection without assuming ownership of it.
    ///
    /// # Safety
    /// The connection stays open and exclusively on the caller's database
    /// queue for the entire borrow. Codecs must not reenter the connection.
    pub unsafe fn borrow(raw: *mut c_void) -> Result<Self, Error> {
        // SAFETY: the connection's lifetime and serialization belong to the caller.
        Ok(Self {
            db: unsafe { Connection::borrow(raw) }?,
        })
    }

    pub fn operation(
        &self,
        id: &[u8],
        read: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut select = self.db.statement(
            c"SELECT value FROM serviceOperation WHERE id = ?",
            &[Bind::Text(id)],
        )?;
        if let Some(mut row) = select.step()? {
            let stored = row.blob(0)?.ok_or(Error::Codec)?;
            read(stored)?;
        }
        Ok(())
    }

    pub fn reserve(
        &mut self,
        operation: Reservation<'_>,
        limits: Limits,
        mut now: impl FnMut() -> f64,
        read_existing: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.prune_at(limits, &mut now)?;
        {
            let mut select = self.db.statement(
                c"SELECT request, value FROM serviceOperation WHERE id = ?",
                &[Bind::Text(operation.id)],
            )?;
            if let Some(mut row) = select.step()? {
                if row.blob(0)? != Some(operation.intent) {
                    return Err(Error::Conflict);
                }
                return read_existing(row.blob(1)?.ok_or(Error::Conflict)?);
            }
        }

        let expiry = match operation.birth {
            OperationBirth::Legacy => Bind::Null,
            OperationBirth::Invalid => return Err(Error::Invalid),
            OperationBirth::Timed(birth) => {
                let instant = self.retention_instant(limits.maximum_age, now)?;
                if birth < instant - limits.maximum_age {
                    return Err(Error::Expired);
                }
                if birth > instant + 300.0 || !birth.is_finite() {
                    return Err(Error::Invalid);
                }
                Bind::Real(birth + limits.maximum_age)
            }
        };
        self.check_capacity(
            operation.intent.len() as i128 + operation.accepted.len() as i128,
            matches!(expiry, Bind::Null),
            limits,
        )?;
        self.db.execute(
            c"INSERT INTO serviceOperation (id, request, value, expiresAt) VALUES (?, ?, ?, ?)",
            &[
                Bind::Text(operation.id),
                Bind::Blob(operation.intent),
                Bind::Blob(operation.accepted),
                expiry,
            ],
        )?;
        Ok(())
    }

    pub fn finish(
        &mut self,
        id: &[u8],
        value: &[u8],
        unknown: &[u8],
        maximum_bytes: i64,
    ) -> Result<Completion, Error> {
        self.db.require_transaction()?;
        let available = {
            let mut select = self.db.statement(c"
                SELECT length(value), (SELECT COALESCE(SUM(length(request) + length(value)), 0) FROM serviceOperation)
                FROM serviceOperation WHERE id = ?", &[Bind::Text(id)])?;
            let row = select.step()?.ok_or(Error::Unknown)?;
            i128::from(maximum_bytes) - i128::from(row.int(1)) + i128::from(row.int(0))
        };
        let overflow = value.len() as i128 > available;
        let bytes = if overflow { unknown } else { value };
        self.db.execute(
            c"UPDATE serviceOperation SET value = ? WHERE id = ?",
            &[Bind::Blob(bytes), Bind::Text(id)],
        )?;
        if self.db.changes() != 1 {
            return Err(Error::Unknown);
        }
        Ok(if overflow {
            Completion::Uncertain
        } else {
            Completion::Stored
        })
    }

    pub fn recover_operations(&mut self, codec: &mut impl RecoveryCodec) -> Result<(), Error> {
        self.db.require_transaction()?;
        let mut after = None;
        loop {
            // Finalize each read before updating the table on the same
            // connection. A rowid bookmark keeps each step indexed and stable.
            let mut select = if let Some(rowid) = after {
                self.db.statement(c"SELECT rowid, value FROM serviceOperation WHERE rowid > ? ORDER BY rowid LIMIT 1", &[Bind::Int(rowid)])?
            } else {
                self.db.statement(
                    c"SELECT rowid, value FROM serviceOperation ORDER BY rowid LIMIT 1",
                    &[],
                )?
            };
            let Some(mut row) = select.step()? else {
                return Ok(());
            };
            let rowid = row.int(0);
            let replacement = codec.recover(row.blob(1)?.ok_or(Error::Codec)?)?;
            drop(select);
            if let Some(value) = replacement {
                self.db.execute(
                    c"UPDATE serviceOperation SET value = ? WHERE rowid = ? AND id = ?",
                    &[
                        Bind::Blob(value.unknown),
                        Bind::Int(rowid),
                        Bind::Text(value.id),
                    ],
                )?;
                if self.db.changes() != 1 {
                    return Err(Error::Codec);
                }
            }
            after = Some(rowid);
        }
    }

    fn check_capacity(&self, incoming: i128, legacy: bool, limits: Limits) -> Result<(), Error> {
        let mut select = self.db.statement(
            c"
            SELECT COUNT(*), COALESCE(SUM(length(request) + length(value)), 0),
                COUNT(*) FILTER (WHERE expiresAt IS NULL) FROM serviceOperation",
            &[],
        )?;
        let row = select.step()?.ok_or(Error::Unknown)?;
        if row.int(0) >= limits.operation_count
            || incoming > i128::from(limits.operation_bytes) - i128::from(row.int(1))
            || (legacy && row.int(2) >= limits.legacy_operation_count)
        {
            return Err(Error::Overloaded);
        }
        Ok(())
    }

    pub fn prune(&mut self, limits: Limits, now: f64) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.prune_at(limits, || now)
    }

    fn prune_at(&self, limits: Limits, now: impl FnOnce() -> f64) -> Result<(), Error> {
        let instant = self.retention_instant(limits.maximum_age, now)?;
        let floor = instant - limits.maximum_age;
        self.db.execute(
            c"UPDATE serviceMetadata SET operationFloor = ? WHERE id = 1",
            &[Bind::Real(floor)],
        )?;
        self.db.execute(
            c"DELETE FROM serviceOperation WHERE expiresAt < ?",
            &[Bind::Real(instant)],
        )?;
        self.db.execute(
            c"DELETE FROM serviceJournal WHERE recordedAt < ?",
            &[Bind::Real(floor)],
        )?;
        self.db.execute(c"
            DELETE FROM serviceJournal WHERE sequence NOT IN (
                SELECT sequence FROM (
                    SELECT sequence, SUM(length(event)) OVER (ORDER BY sequence DESC) AS retainedBytes
                    FROM serviceJournal
                ) WHERE retainedBytes <= ?
            )", &[Bind::Int(limits.journal_bytes)])?;
        Ok(())
    }

    pub fn append_journal(
        &mut self,
        event: &[u8],
        live: bool,
        retention: i64,
        maximum_age: f64,
        now: f64,
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        let next = {
            let mut select = self
                .db
                .statement(c"SELECT sequence FROM serviceMetadata WHERE id = 1", &[])?;
            select
                .step()?
                .map_or(0, |row| row.int(0))
                .checked_add(1)
                .ok_or(Error::Overloaded)?
        };
        let instant = self.retention_instant(maximum_age, || now)?;
        self.db.execute(
            c"INSERT INTO serviceJournal (sequence, event, live, recordedAt) VALUES (?, ?, ?, ?)",
            &[
                Bind::Int(next),
                Bind::Blob(event),
                Bind::Int(i64::from(live)),
                Bind::Real(instant),
            ],
        )?;
        self.db.execute(
            c"UPDATE serviceMetadata SET sequence = ? WHERE id = 1",
            &[Bind::Int(next)],
        )?;
        self.db.execute(
            c"DELETE FROM serviceJournal WHERE sequence <= ?",
            &[Bind::Int(next.saturating_sub(retention))],
        )?;
        Ok(())
    }

    fn retention_instant(&self, maximum_age: f64, now: impl FnOnce() -> f64) -> Result<f64, Error> {
        let mut select = self.db.statement(
            c"SELECT operationFloor FROM serviceMetadata WHERE id = 1",
            &[],
        )?;
        let minimum = select.step()?.map_or(0.0, |row| row.real(0)) + maximum_age;
        let now = now();
        Ok(if now < minimum { minimum } else { now })
    }
}
