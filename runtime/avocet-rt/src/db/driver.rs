use std::ffi::CString;
use std::io;
use std::path::Path;

use libloading::Library;

macro_rules! c_api {
    ($($name:ident($($args:ty),*) -> $ret:ty;)*) => {
        #[allow(non_snake_case)]
        struct Api {
            _library: Library,
            $($name: unsafe extern "C" fn($($args),*) -> $ret,)*
        }

        impl Api {
            #[allow(non_snake_case)]
            fn new(library: Library) -> io::Result<Self> {
                // SAFETY: These signatures match the named functions in the driver C API.
                $(let $name = *unsafe { library.get(concat!(stringify!($name), "\0").as_bytes()) }
                    .map_err(io::Error::other)?;)*
                Ok(Self { _library: library, $($name,)* })
            }
        }
    };
}

mod postgres;
mod sqlite;

pub(super) type Rows = Vec<Vec<Option<String>>>;
pub(super) type Params = Vec<Option<String>>;

pub(super) enum Driver {
    Sqlite(sqlite::Driver),
    Postgres(postgres::Driver),
}

impl Driver {
    pub(super) fn sqlite() -> io::Result<Self> {
        sqlite::Driver::load().map(Self::Sqlite)
    }

    pub(super) fn postgres() -> io::Result<Self> {
        postgres::Driver::load().map(Self::Postgres)
    }

    pub(super) fn connect(&self, url: &str) -> io::Result<Connection> {
        match self {
            Self::Sqlite(driver) => driver.connect(url).map(Connection::Sqlite),
            Self::Postgres(driver) => driver.connect(url).map(Connection::Postgres),
        }
    }
}

pub(super) enum Connection {
    Sqlite(sqlite::Connection),
    Postgres(postgres::Connection),
}

impl Connection {
    pub(super) fn parameter_marker(&self) -> char {
        match self {
            Self::Sqlite(_) => '?',
            Self::Postgres(_) => '$',
        }
    }

    pub(super) fn query(&mut self, sql: &str, params: &[Option<String>]) -> io::Result<Rows> {
        match self {
            Self::Sqlite(conn) => conn.query(sql, params),
            Self::Postgres(conn) => conn.query(sql, params),
        }
    }

    pub(super) fn transaction_open(&self) -> bool {
        match self {
            Self::Sqlite(conn) => conn.transaction_open(),
            Self::Postgres(conn) => conn.transaction_open(),
        }
    }

    pub(super) fn can_commit(&self) -> bool {
        match self {
            Self::Sqlite(conn) => conn.transaction_open(),
            Self::Postgres(conn) => conn.can_commit(),
        }
    }

    pub(super) fn recycle(&mut self) -> io::Result<()> {
        if self.transaction_open() {
            self.query("ROLLBACK", &[])?;
        }
        if let Self::Postgres(conn) = self {
            conn.query("DISCARD ALL", &[])?;
            conn.set_utf8()?;
        }
        Ok(())
    }
}

fn c_string(text: &str) -> io::Result<CString> {
    CString::new(text).map_err(|_| super::invalid("DB input contains a NUL byte"))
}

fn load_library(env: &str, defaults: &[&str]) -> io::Result<Library> {
    if let Some(path) = std::env::var_os(env) {
        let path = Path::new(&path);
        if !path.is_absolute() {
            return Err(super::invalid(format!(
                "{env} requires an absolute library path"
            )));
        }
        return open_library(path).map_err(io::Error::other);
    }
    let mut error = None;
    for name in defaults {
        match open_library(Path::new(name)) {
            Ok(library) => return Ok(library),
            Err(err) => error = Some(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "cannot load {}; set {env} to its absolute path ({})",
            defaults.join(" or "),
            error.unwrap()
        ),
    ))
}

#[cfg(windows)]
fn open_library(path: &Path) -> Result<Library, libloading::Error> {
    use libloading::os::windows::{
        LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LOAD_LIBRARY_SEARCH_SYSTEM32, Library as WindowsLibrary,
    };
    let flags = if path == Path::new("winsqlite3.dll") {
        LOAD_LIBRARY_SEARCH_SYSTEM32
    } else if path.is_absolute() {
        LOAD_LIBRARY_SEARCH_DEFAULT_DIRS | LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
    } else {
        LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
    };
    // SAFETY: Load the requested native driver, using standard directories for its dependencies.
    unsafe { WindowsLibrary::load_with_flags(path, flags) }.map(Into::into)
}

#[cfg(not(windows))]
fn open_library(path: &Path) -> Result<Library, libloading::Error> {
    // SAFETY: The names are system drivers or an absolute path configured by the user.
    unsafe { Library::new(path) }
}
