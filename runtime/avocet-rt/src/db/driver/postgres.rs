use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::io;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use libloading::Library;

use super::{Rows, c_string, load_library};

type Db = *mut c_void;
type QueryResult = *mut c_void;

c_api! {
    PQconnectdbParams(*const *const c_char, *const *const c_char, c_int) -> Db;
    PQfinish(Db) -> ();
    PQstatus(Db) -> c_int;
    PQerrorMessage(Db) -> *const c_char;
    PQsetClientEncoding(Db, *const c_char) -> c_int;
    PQtransactionStatus(Db) -> c_int;
    PQexecParams(Db, *const c_char, c_int, *const c_uint, *const *const c_char, *const c_int, *const c_int, c_int) -> QueryResult;
    PQresultErrorMessage(QueryResult) -> *const c_char;
    PQresultStatus(QueryResult) -> c_int;
    PQclear(QueryResult) -> ();
    PQntuples(QueryResult) -> c_int;
    PQnfields(QueryResult) -> c_int;
    PQgetisnull(QueryResult, c_int, c_int) -> c_int;
    PQgetvalue(QueryResult, c_int, c_int) -> *const c_char;
    PQgetlength(QueryResult, c_int, c_int) -> c_int;
}

const CONNECTION_OK: c_int = 0;
const COMMAND_OK: c_int = 1;
const TUPLES_OK: c_int = 2;
const TRANS_INTRANS: c_int = 2;
const TRANS_INERROR: c_int = 3;

pub(in crate::db) struct Driver(Arc<Api>);

impl Driver {
    pub(super) fn load() -> io::Result<Self> {
        let names: &[&str] = if cfg!(windows) {
            &["libpq.dll"]
        } else if cfg!(target_os = "macos") {
            &["libpq.5.dylib", "libpq.dylib"]
        } else {
            &["libpq.so.5", "libpq.so"]
        };
        Ok(Self(Arc::new(Api::new(load_library(
            "AVOCET_POSTGRES_LIB",
            names,
        )?)?)))
    }

    pub(super) fn connect(&self, url: &str) -> io::Result<Connection> {
        let conninfo = c_string(url)?;
        let keys = [c"connect_timeout".as_ptr(), c"dbname".as_ptr(), ptr::null()];
        let values = [c"5".as_ptr(), conninfo.as_ptr(), ptr::null()];
        let db = unsafe { (self.0.PQconnectdbParams)(keys.as_ptr(), values.as_ptr(), 1) };
        let db = NonNull::new(db)
            .ok_or_else(|| io::Error::other("libpq failed to allocate a connection"))?;
        let mut conn = Connection {
            api: self.0.clone(),
            db,
        };
        if unsafe { (conn.api.PQstatus)(conn.db.as_ptr()) } != CONNECTION_OK {
            return Err(conn.error());
        }
        conn.set_utf8()?;
        Ok(conn)
    }
}

pub(in crate::db) struct Connection {
    api: Arc<Api>,
    db: NonNull<c_void>,
}

// SAFETY: libpq permits moving a connection between threads. The pool serializes its use.
unsafe impl Send for Connection {}

impl Connection {
    fn error(&self) -> io::Error {
        let message = unsafe { CStr::from_ptr((self.api.PQerrorMessage)(self.db.as_ptr())) };
        io::Error::other(format!("PostgreSQL: {}", message.to_string_lossy().trim()))
    }

    pub(super) fn set_utf8(&mut self) -> io::Result<()> {
        if unsafe { (self.api.PQsetClientEncoding)(self.db.as_ptr(), c"UTF8".as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(self.error())
        }
    }

    pub(super) fn transaction_open(&self) -> bool {
        matches!(
            unsafe { (self.api.PQtransactionStatus)(self.db.as_ptr()) },
            TRANS_INTRANS | TRANS_INERROR
        )
    }

    pub(super) fn can_commit(&self) -> bool {
        unsafe { (self.api.PQtransactionStatus)(self.db.as_ptr()) == TRANS_INTRANS }
    }

    pub(super) fn query(&mut self, sql: &str, params: &[Option<String>]) -> io::Result<Rows> {
        let sql = c_string(sql)?;
        let params = params
            .iter()
            .map(|value| value.as_deref().map(c_string).transpose())
            .collect::<io::Result<Vec<_>>>()?;
        let values: Vec<_> = params
            .iter()
            .map(|p| p.as_ref().map_or(ptr::null(), |p| p.as_ptr()))
            .collect();
        let count = c_int::try_from(values.len()).map_err(io::Error::other)?;
        let result = unsafe {
            (self.api.PQexecParams)(
                self.db.as_ptr(),
                sql.as_ptr(),
                count,
                ptr::null(),
                values.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
            )
        };
        let result = NonNull::new(result).ok_or_else(|| self.error())?;
        let result = ResultSet {
            api: &self.api,
            ptr: result.as_ptr(),
        };
        match unsafe { (self.api.PQresultStatus)(result.ptr) } {
            COMMAND_OK => Ok(Vec::new()),
            TUPLES_OK => result.rows(),
            _ => {
                let message =
                    unsafe { CStr::from_ptr((self.api.PQresultErrorMessage)(result.ptr)) };
                Err(io::Error::other(format!(
                    "PostgreSQL: {}",
                    message.to_string_lossy().trim()
                )))
            }
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe { (self.api.PQfinish)(self.db.as_ptr()) };
    }
}

struct ResultSet<'a> {
    api: &'a Api,
    ptr: QueryResult,
}

impl ResultSet<'_> {
    fn rows(&self) -> io::Result<Rows> {
        let (rows, columns) = unsafe {
            (
                (self.api.PQntuples)(self.ptr),
                (self.api.PQnfields)(self.ptr),
            )
        };
        (0..rows)
            .map(|row| {
                (0..columns)
                    .map(|column| self.column(row, column))
                    .collect()
            })
            .collect()
    }

    fn column(&self, row: c_int, column: c_int) -> io::Result<Option<String>> {
        unsafe {
            if (self.api.PQgetisnull)(self.ptr, row, column) != 0 {
                return Ok(None);
            }
            let value = (self.api.PQgetvalue)(self.ptr, row, column);
            let len = (self.api.PQgetlength)(self.ptr, row, column) as usize;
            let bytes = std::slice::from_raw_parts(value.cast(), len);
            let text = std::str::from_utf8(bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            Ok(Some(text.to_owned()))
        }
    }
}

impl Drop for ResultSet<'_> {
    fn drop(&mut self) {
        unsafe { (self.api.PQclear)(self.ptr) };
    }
}
