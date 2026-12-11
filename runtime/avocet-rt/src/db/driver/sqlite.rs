use std::ffi::{CStr, c_char, c_int, c_void};
use std::io;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use libloading::Library;

use super::{Rows, c_string, load_library};

type Db = *mut c_void;
type Stmt = *mut c_void;
type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;

c_api! {
    sqlite3_open_v2(*const c_char, *mut Db, c_int, *const c_char) -> c_int;
    sqlite3_close(Db) -> c_int;
    sqlite3_errmsg(Db) -> *const c_char;
    sqlite3_busy_timeout(Db, c_int) -> c_int;
    sqlite3_get_autocommit(Db) -> c_int;
    sqlite3_prepare_v2(Db, *const c_char, c_int, *mut Stmt, *mut *const c_char) -> c_int;
    sqlite3_finalize(Stmt) -> c_int;
    sqlite3_bind_parameter_count(Stmt) -> c_int;
    sqlite3_bind_null(Stmt, c_int) -> c_int;
    sqlite3_bind_text(Stmt, c_int, *const c_char, c_int, Destructor) -> c_int;
    sqlite3_step(Stmt) -> c_int;
    sqlite3_column_count(Stmt) -> c_int;
    sqlite3_column_type(Stmt, c_int) -> c_int;
    sqlite3_column_text(Stmt, c_int) -> *const u8;
    sqlite3_column_bytes(Stmt, c_int) -> c_int;
}

const OK: c_int = 0;
const NULL: c_int = 5;
const ROW: c_int = 100;
const DONE: c_int = 101;
const OPEN_READ_WRITE_CREATE_FULL_MUTEX: c_int = 0x02 | 0x04 | 0x10000;

pub(in crate::db) struct Driver(Arc<Api>);

impl Driver {
    pub(super) fn load() -> io::Result<Self> {
        let names: &[&str] = if cfg!(windows) {
            &["winsqlite3.dll"]
        } else if cfg!(target_os = "macos") {
            &["/usr/lib/libsqlite3.dylib", "libsqlite3.dylib"]
        } else {
            &["libsqlite3.so.0", "libsqlite3.so"]
        };
        Ok(Self(Arc::new(Api::new(load_library(
            "AVOCET_SQLITE_LIB",
            names,
        )?)?)))
    }

    pub(super) fn connect(&self, path: &str) -> io::Result<Connection> {
        let path = c_string(path)?;
        let mut db = ptr::null_mut();
        let status = unsafe {
            (self.0.sqlite3_open_v2)(
                path.as_ptr(),
                &mut db,
                OPEN_READ_WRITE_CREATE_FULL_MUTEX,
                ptr::null(),
            )
        };
        let db = NonNull::new(db)
            .ok_or_else(|| io::Error::other("SQLite failed to allocate a connection"))?;
        let conn = Connection {
            api: self.0.clone(),
            db,
        };
        conn.check(status)?;
        conn.check(unsafe { (conn.api.sqlite3_busy_timeout)(db.as_ptr(), 5_000) })?;
        Ok(conn)
    }
}

pub(in crate::db) struct Connection {
    api: Arc<Api>,
    db: NonNull<c_void>,
}

// SAFETY: SQLite uses FULLMUTEX, and the Rust connection is only used by one job at a time.
unsafe impl Send for Connection {}

impl Connection {
    fn check(&self, status: c_int) -> io::Result<()> {
        if status == OK {
            return Ok(());
        }
        let message = unsafe { CStr::from_ptr((self.api.sqlite3_errmsg)(self.db.as_ptr())) };
        Err(io::Error::other(format!(
            "SQLite ({status}): {}",
            message.to_string_lossy()
        )))
    }

    pub(super) fn transaction_open(&self) -> bool {
        unsafe { (self.api.sqlite3_get_autocommit)(self.db.as_ptr()) == 0 }
    }

    pub(super) fn query(&mut self, sql: &str, params: &[Option<String>]) -> io::Result<Rows> {
        let sql = c_string(sql)?;
        let mut stmt = ptr::null_mut();
        let mut tail = ptr::null();
        self.check(unsafe {
            (self.api.sqlite3_prepare_v2)(self.db.as_ptr(), sql.as_ptr(), -1, &mut stmt, &mut tail)
        })?;
        let stmt =
            NonNull::new(stmt).ok_or_else(|| super::super::invalid("expected a SQL statement"))?;
        let statement = Statement {
            api: &self.api,
            stmt: stmt.as_ptr(),
        };
        if !unsafe { CStr::from_ptr(tail) }
            .to_string_lossy()
            .trim()
            .is_empty()
        {
            return Err(super::super::invalid("expected one SQL statement"));
        }
        if params.len()
            != unsafe { (self.api.sqlite3_bind_parameter_count)(statement.stmt) } as usize
        {
            return Err(super::super::invalid("SQL parameter count mismatch"));
        }
        for (idx, value) in params.iter().enumerate() {
            let index = (idx + 1) as c_int;
            let status = unsafe {
                match value {
                    Some(value) => {
                        let len = c_int::try_from(value.len()).map_err(io::Error::other)?;
                        // SQLITE_STATIC: the input outlives the statement and every step.
                        (self.api.sqlite3_bind_text)(
                            statement.stmt,
                            index,
                            value.as_ptr().cast(),
                            len,
                            None,
                        )
                    }
                    None => (self.api.sqlite3_bind_null)(statement.stmt, index),
                }
            };
            self.check(status)?;
        }
        let columns = unsafe { (self.api.sqlite3_column_count)(statement.stmt) };
        let mut rows = Vec::new();
        loop {
            match unsafe { (self.api.sqlite3_step)(statement.stmt) } {
                DONE => return Ok(rows),
                ROW => rows.push(
                    (0..columns)
                        .map(|i| statement.column(i))
                        .collect::<io::Result<_>>()?,
                ),
                status => return self.check(status).map(|()| rows),
            }
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe { (self.api.sqlite3_close)(self.db.as_ptr()) };
    }
}

struct Statement<'a> {
    api: &'a Api,
    stmt: Stmt,
}

impl Statement<'_> {
    fn column(&self, index: c_int) -> io::Result<Option<String>> {
        unsafe {
            if (self.api.sqlite3_column_type)(self.stmt, index) == NULL {
                return Ok(None);
            }
            let data = (self.api.sqlite3_column_text)(self.stmt, index);
            if data.is_null() {
                return Err(io::Error::other("SQLite could not read a column as text"));
            }
            let bytes = (self.api.sqlite3_column_bytes)(self.stmt, index) as usize;
            let value = std::str::from_utf8(std::slice::from_raw_parts(data, bytes))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            Ok(Some(value.to_owned()))
        }
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe { (self.api.sqlite3_finalize)(self.stmt) };
    }
}
