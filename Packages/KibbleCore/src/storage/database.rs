use super::{Error, Storage};
use core::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr::{self, NonNull},
};

const OPEN_READONLY: c_int = 0x0000_0001;
const OPEN_READWRITE: c_int = 0x0000_0002;
const OPEN_CREATE: c_int = 0x0000_0004;
const OPEN_PRIVATECACHE: c_int = 0x0004_0000;
#[cfg(feature = "service-host")]
const OPEN_NOFOLLOW: c_int = 0x0100_0000;
const BUSY_TIMEOUT_MS: c_int = 5000;

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close_v2(db: *mut c_void) -> c_int;
    fn sqlite3_busy_timeout(db: *mut c_void, milliseconds: c_int) -> c_int;
    #[cfg(feature = "service-host")]
    fn sqlite3_db_readonly(db: *mut c_void, schema: *const c_char) -> c_int;
}

/// An independently owned SQLite connection for one account or registry.
/// The caller controls database initialization and any migration backfills.
pub struct Database {
    raw: NonNull<c_void>,
    reusable: bool,
}

impl Database {
    /// Opens a UTF-8 SQLite filename, or `:memory:` for a private test database.
    /// Foreign keys are enabled before the first transaction.
    pub fn open(path: &CStr) -> Result<Self, Error> {
        Self::open_with_flags(path, OPEN_READWRITE | OPEN_CREATE)
    }

    /// Opens an existing database without creating it or acquiring write access.
    pub fn open_read_only(path: &CStr) -> Result<Self, Error> {
        Self::open_with_flags(path, OPEN_READONLY)
    }

    /// Opens a service database as a writer while the host holds its lease.
    /// Only provisioning callers may create a new file.
    #[cfg(feature = "service-host")]
    pub(crate) fn open_service_writer(path: &CStr, create: bool) -> Result<Self, Error> {
        let flags = OPEN_READWRITE | OPEN_NOFOLLOW | if create { OPEN_CREATE } else { 0 };
        let database = Self::open_with_flags(path, flags)?;
        // SQLite may fall back to a read-only open when the file is unwritable.
        // SAFETY: the connection and NUL-terminated schema name are live.
        if unsafe { sqlite3_db_readonly(database.raw.as_ptr(), c"main".as_ptr()) } != 0 {
            return Err(Error::Sqlite(super::sqlite::READONLY));
        }
        Ok(database)
    }

    fn open_with_flags(path: &CStr, flags: c_int) -> Result<Self, Error> {
        let mut raw = ptr::null_mut();
        // SAFETY: the path is NUL terminated and `raw` is a live out pointer.
        let code = unsafe {
            sqlite3_open_v2(
                path.as_ptr(),
                &mut raw,
                flags | OPEN_PRIVATECACHE,
                ptr::null(),
            )
        };
        // SQLite can return a connection on failure. Its owner still closes it.
        let raw = NonNull::new(raw).ok_or(Error::Sqlite(code))?;
        let database = Self {
            raw,
            reusable: true,
        };
        if code != 0 {
            return Err(Error::Sqlite(code));
        }
        // SAFETY: this owner has exclusive access to the connection.
        let code = unsafe { sqlite3_busy_timeout(raw.as_ptr(), BUSY_TIMEOUT_MS) };
        if code != 0 {
            return Err(Error::Sqlite(code));
        }
        // SAFETY: initialization borrows the connection only for this statement.
        unsafe { Storage::borrow(raw.as_ptr()) }?
            .db
            .execute(c"PRAGMA foreign_keys = ON", &[])?;
        Ok(database)
    }

    /// Reads multiple values in one SQLite snapshot.
    pub fn read<T>(
        &mut self,
        body: impl FnOnce(&Storage<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let transaction = self.start(c"BEGIN DEFERRED")?;
        let value = body(&transaction.storage)?;
        transaction.commit()?;
        Ok(value)
    }

    /// Acquires the write lock before calling `body`. Errors and unwinding
    /// roll back the transaction before the connection can be reused.
    pub fn write<T>(
        &mut self,
        body: impl FnOnce(&mut Storage<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut transaction = self.start(c"BEGIN IMMEDIATE")?;
        let value = body(&mut transaction.storage)?;
        transaction.commit()?;
        Ok(value)
    }

    fn start(&mut self, begin: &CStr) -> Result<Transaction<'_>, Error> {
        if !self.reusable {
            return Err(Error::Sqlite(super::sqlite::MISUSE));
        }
        // SAFETY: the transaction holds the exclusive borrow of this owner.
        let storage = unsafe { Storage::borrow(self.raw.as_ptr()) }?;
        storage.db.execute(begin, &[])?;
        Ok(Transaction {
            storage,
            reusable: &mut self.reusable,
        })
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: all statements and transactions are scoped to this owner.
        unsafe { sqlite3_close_v2(self.raw.as_ptr()) };
    }
}

struct Transaction<'a> {
    storage: Storage<'a>,
    reusable: &'a mut bool,
}

impl Transaction<'_> {
    fn commit(self) -> Result<(), Error> {
        self.storage.db.execute(c"COMMIT", &[])?;
        Ok(())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        let db = &self.storage.db;
        if db.require_transaction().is_ok() && db.execute(c"ROLLBACK", &[]).is_err() {
            // A failed rollback leaves the state uncertain. Closing the owner
            // discards the connection, including any transaction still open.
            *self.reusable = false;
        }
    }
}
