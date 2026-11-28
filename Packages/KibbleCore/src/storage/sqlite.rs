use super::Error;
use core::{
    ffi::{CStr, c_char, c_int, c_void},
    marker::PhantomData,
    ptr::{self, NonNull},
    slice,
};

pub(super) const MISUSE: i32 = 21;
#[cfg(feature = "service-host")]
pub(super) const READONLY: i32 = 8;
const SQL_ERROR: i32 = 1;
const TOOBIG: i32 = 18;
const NOMEM: i32 = 7;
const INTEGER: i32 = 1;
const FLOAT: i32 = 2;
const TEXT: i32 = 3;
const BLOB: i32 = 4;
const NULL: i32 = 5;
const ROW: i32 = 100;
const DONE: i32 = 101;
const VARIABLE_NUMBER: i32 = 9;

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_get_autocommit(db: *mut c_void) -> c_int;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        callback: Option<
            unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int,
        >,
        context: *mut c_void,
        error_message: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        len: c_int,
        stmt: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(stmt: *mut c_void) -> c_int;
    fn sqlite3_bind_null(stmt: *mut c_void, slot: c_int) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut c_void, slot: c_int, value: i64) -> c_int;
    fn sqlite3_bind_double(stmt: *mut c_void, slot: c_int, value: f64) -> c_int;
    fn sqlite3_bind_blob(
        stmt: *mut c_void,
        slot: c_int,
        value: *const c_void,
        len: c_int,
        drop_value: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut c_void,
        slot: c_int,
        value: *const c_char,
        len: c_int,
        drop_value: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut c_void) -> c_int;
    fn sqlite3_changes(db: *mut c_void) -> c_int;
    fn sqlite3_column_count(stmt: *mut c_void) -> c_int;
    fn sqlite3_column_name(stmt: *mut c_void, column: c_int) -> *const c_char;
    fn sqlite3_column_type(stmt: *mut c_void, column: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut c_void, column: c_int) -> i64;
    fn sqlite3_column_double(stmt: *mut c_void, column: c_int) -> f64;
    fn sqlite3_column_blob(stmt: *mut c_void, column: c_int) -> *const c_void;
    fn sqlite3_column_text(stmt: *mut c_void, column: c_int) -> *const c_char;
    fn sqlite3_column_bytes(stmt: *mut c_void, column: c_int) -> c_int;
    fn sqlite3_str_new(db: *mut c_void) -> *mut c_void;
    fn sqlite3_str_appendall(builder: *mut c_void, text: *const c_char);
    fn sqlite3_str_errcode(builder: *mut c_void) -> c_int;
    fn sqlite3_str_finish(builder: *mut c_void) -> *mut c_char;
    fn sqlite3_free(pointer: *mut c_void);
    fn sqlite3_limit(db: *mut c_void, category: c_int, value: c_int) -> c_int;
}

pub(super) enum Bind<'a> {
    Null,
    Int(i64),
    Real(f64),
    Blob(&'a [u8]),
    Text(&'a [u8]),
}

pub(super) struct Connection<'host> {
    raw: NonNull<c_void>,
    borrowed: PhantomData<&'host mut c_void>,
}

impl Connection<'_> {
    /// The caller holds exclusive access to this live SQLite connection.
    pub(super) unsafe fn borrow(raw: *mut c_void) -> Result<Self, i32> {
        let raw = NonNull::new(raw).ok_or(MISUSE)?;
        Ok(Self {
            raw,
            borrowed: PhantomData,
        })
    }

    pub(super) fn require_transaction(&self) -> Result<(), i32> {
        // SAFETY: the host keeps the serialized connection open for this borrow.
        if unsafe { sqlite3_get_autocommit(self.raw.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(MISUSE)
        }
    }

    pub(super) fn statement<'a>(
        &'a self,
        sql: &CStr,
        parameters: &[Bind<'a>],
    ) -> Result<Statement<'a>, i32> {
        let mut raw = ptr::null_mut();
        // SAFETY: `sql` is NUL terminated and the out pointer is live.
        check(unsafe {
            sqlite3_prepare_v2(
                self.raw.as_ptr(),
                sql.as_ptr(),
                -1,
                &mut raw,
                ptr::null_mut(),
            )
        })?;
        let mut statement = Statement {
            raw: NonNull::new(raw).ok_or(MISUSE)?,
            borrowed: PhantomData,
        };
        for (index, value) in (1..).zip(parameters) {
            statement.bind(index, value)?;
        }
        Ok(statement)
    }

    pub(super) fn execute(&self, sql: &CStr, parameters: &[Bind<'_>]) -> Result<(), i32> {
        if self.statement(sql, parameters)?.step()?.is_some() {
            Err(MISUSE)
        } else {
            Ok(())
        }
    }

    pub(super) fn execute_script(&self, sql: &CStr) -> Result<(), i32> {
        // SAFETY: the connection and terminated SQL are live throughout the call.
        check(unsafe {
            sqlite3_exec(
                self.raw.as_ptr(),
                sql.as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })
    }

    /// Executes a fixed statement with a variable-length bound ID list.
    /// The prefix and suffix are SQL literals. IDs never become SQL text.
    pub(super) fn execute_text_list<'a>(
        &self,
        prefix: &CStr,
        suffix: &CStr,
        fixed: &[Bind<'_>],
        ids: impl ExactSizeIterator<Item = Result<&'a [u8], Error>>,
    ) -> Result<(), Error> {
        // SAFETY: the connection is live and -1 reads the configured limit.
        let limit = unsafe { sqlite3_limit(self.raw.as_ptr(), VARIABLE_NUMBER, -1) };
        if ids.len().saturating_add(fixed.len()) > limit as usize {
            return Err(Error::Sqlite(SQL_ERROR));
        }
        // SAFETY: SQLite owns the builder and bounds it by the connection's limits.
        // Its finished buffer belongs to `SqliteString` and outlives the statement.
        let sql = unsafe {
            let builder = sqlite3_str_new(self.raw.as_ptr());
            sqlite3_str_appendall(builder, prefix.as_ptr());
            if ids.len() != 0 {
                sqlite3_str_appendall(builder, c"?".as_ptr());
                for _ in 1..ids.len() {
                    sqlite3_str_appendall(builder, c",?".as_ptr());
                }
            }
            sqlite3_str_appendall(builder, suffix.as_ptr());
            let code = sqlite3_str_errcode(builder);
            let sql = SqliteString(sqlite3_str_finish(builder));
            check(code)?;
            sql
        };
        if sql.0.is_null() {
            return Err(Error::Sqlite(NOMEM));
        }
        // SAFETY: the builder returned a non-null, terminated SQLite string.
        let mut statement = self.statement(unsafe { CStr::from_ptr(sql.0) }, fixed)?;
        for (index, id) in (1 + fixed.len()..).zip(ids) {
            let index = i32::try_from(index).map_err(|_| Error::Sqlite(TOOBIG))?;
            statement.bind(index, &Bind::Text(id?))?;
        }
        if statement.step()?.is_some() {
            return Err(Error::Sqlite(MISUSE));
        }
        Ok(())
    }

    pub(super) fn changes(&self) -> i32 {
        // SAFETY: SQLite owns the connection and no other thread is using it.
        unsafe { sqlite3_changes(self.raw.as_ptr()) }
    }
}

struct SqliteString(*mut c_char);

impl Drop for SqliteString {
    fn drop(&mut self) {
        // SAFETY: this buffer came from sqlite3_str_finish, or is null.
        unsafe { sqlite3_free(self.0.cast()) };
    }
}

pub(super) struct Statement<'a> {
    raw: NonNull<c_void>,
    // SQLITE_STATIC bindings borrow their bytes until this statement is finalized.
    borrowed: PhantomData<&'a [u8]>,
}

impl<'a> Statement<'a> {
    fn bind(&mut self, slot: i32, value: &Bind<'a>) -> Result<(), i32> {
        let raw = self.raw.as_ptr();
        // SAFETY: the statement is live. Blob and text inputs outlive its finalize.
        let code = unsafe {
            match value {
                Bind::Null => sqlite3_bind_null(raw, slot),
                Bind::Int(int) => sqlite3_bind_int64(raw, slot, *int),
                Bind::Real(real) => sqlite3_bind_double(raw, slot, *real),
                Bind::Blob(bytes) => {
                    sqlite3_bind_blob(raw, slot, bytes.as_ptr().cast(), len(bytes)?, None)
                }
                Bind::Text(bytes) => {
                    // GRDB bound legacy keys as NUL-terminated text. Keep those
                    // keys addressable when reading the existing database.
                    let key = bytes.split(|&byte| byte == 0).next().unwrap_or_default();
                    sqlite3_bind_text(raw, slot, key.as_ptr().cast(), len(key)?, None)
                }
            }
        };
        check(code)
    }

    pub(super) fn step(&mut self) -> Result<Option<Row<'_>>, i32> {
        // SAFETY: this mutable borrow is exclusive of all outstanding rows.
        match unsafe { sqlite3_step(self.raw.as_ptr()) } {
            ROW => Ok(Some(Row {
                raw: self.raw,
                borrowed: PhantomData,
            })),
            DONE => Ok(None),
            code => Err(code),
        }
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        // SAFETY: this is the unique owner. Step errors were returned to the caller.
        unsafe { sqlite3_finalize(self.raw.as_ptr()) };
    }
}

pub(super) struct Row<'stmt> {
    raw: NonNull<c_void>,
    borrowed: PhantomData<&'stmt mut c_void>,
}

pub enum ColumnValue<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(&'a [u8]),
    Blob(&'a [u8]),
}

impl Row<'_> {
    pub(super) fn visit_columns(
        &mut self,
        mut read: impl FnMut(&[u8], ColumnValue<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let raw = self.raw.as_ptr();
        // SAFETY: the row holds the statement live. Column names remain valid
        // during each synchronous call, and values are read in their own types.
        for index in 0..unsafe { sqlite3_column_count(raw) } {
            let name = unsafe { sqlite3_column_name(raw, index) };
            if name.is_null() {
                return Err(NOMEM.into());
            }
            let name = unsafe { CStr::from_ptr(name) }.to_bytes();
            let value = match unsafe { sqlite3_column_type(raw, index) } {
                INTEGER => ColumnValue::Integer(self.int(index)),
                FLOAT => ColumnValue::Real(self.real(index)),
                TEXT => ColumnValue::Text(self.text(index)?.ok_or(MISUSE)?),
                BLOB => ColumnValue::Blob(self.blob(index)?.ok_or(MISUSE)?),
                NULL => ColumnValue::Null,
                _ => return Err(MISUSE.into()),
            };
            read(name, value)?;
        }
        Ok(())
    }

    pub(super) fn optional_int(&self, column: i32) -> Option<i64> {
        // SAFETY: the fixed SELECT column belongs to this live row.
        (unsafe { sqlite3_column_type(self.raw.as_ptr(), column) } != NULL)
            .then(|| self.int(column))
    }

    pub(super) fn int(&self, column: i32) -> i64 {
        // SAFETY: Row exists only after SQLITE_ROW. Callers use fixed SELECT columns.
        unsafe { sqlite3_column_int64(self.raw.as_ptr(), column) }
    }

    pub(super) fn real(&self, column: i32) -> f64 {
        // SAFETY: Row exists only after SQLITE_ROW. Callers use fixed SELECT columns.
        unsafe { sqlite3_column_double(self.raw.as_ptr(), column) }
    }

    pub(super) fn optional_real(&self, column: i32) -> Option<f64> {
        // SAFETY: the fixed SELECT column belongs to this live row.
        (unsafe { sqlite3_column_type(self.raw.as_ptr(), column) } != NULL)
            .then(|| self.real(column))
    }

    pub(super) fn text(&mut self, column: i32) -> Result<Option<&[u8]>, i32> {
        // SAFETY: the exclusive row borrow prevents another column conversion.
        unsafe { self.text_column(column) }
    }

    pub(super) fn text_pair(
        &mut self,
        first: i32,
        second: i32,
    ) -> Result<(&[u8], Option<&[u8]>), i32> {
        // SAFETY: both columns are requested as UTF-8. The exclusive borrow
        // prevents any other column conversions while the pair is in use.
        unsafe {
            Ok((
                self.text_column(first)?.ok_or(MISUSE)?,
                self.text_column(second)?,
            ))
        }
    }

    unsafe fn text_column(&self, column: i32) -> Result<Option<&[u8]>, i32> {
        let raw = self.raw.as_ptr();
        // SAFETY: SQLite provides NUL-terminated UTF-8 through the row lifetime
        // if this column is not converted. Stop at the first NUL to match GRDB.
        unsafe {
            if sqlite3_column_type(raw, column) == NULL {
                return Ok(None);
            }
            let value = sqlite3_column_text(raw, column).cast::<u8>();
            if value.is_null() {
                return Err(NOMEM);
            }
            let count = usize::try_from(sqlite3_column_bytes(raw, column)).map_err(|_| MISUSE)?;
            let bytes = slice::from_raw_parts(value, count);
            Ok(bytes.split(|&byte| byte == 0).next())
        }
    }

    pub(super) fn blob(&mut self, column: i32) -> Result<Option<&[u8]>, i32> {
        let raw = self.raw.as_ptr();
        // SAFETY: the row is live. Conversion and the buffer length use the same
        // SQLite representation. The borrow prevents later column conversions.
        unsafe {
            if sqlite3_column_type(raw, column) == NULL {
                return Ok(None);
            }
            let bytes = sqlite3_column_blob(raw, column).cast::<u8>();
            let count = usize::try_from(sqlite3_column_bytes(raw, column)).map_err(|_| MISUSE)?;
            if count == 0 {
                return Ok(Some(&[]));
            }
            if bytes.is_null() {
                return Err(NOMEM);
            }
            Ok(Some(slice::from_raw_parts(bytes, count)))
        }
    }
}

fn check(code: i32) -> Result<(), i32> {
    if code == 0 { Ok(()) } else { Err(code) }
}

fn len(bytes: &[u8]) -> Result<i32, i32> {
    bytes.len().try_into().map_err(|_| TOOBIG)
}
