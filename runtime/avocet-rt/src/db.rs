use std::collections::HashSet;
use std::io;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::alloc::{alloc_typed, drop_typed};
use crate::collections::{
    avocet_list_get, avocet_list_len, avocet_tagged_field, avocet_tagged_new1,
};
use crate::net::{entry, runtime, wait};
use crate::sys::{arg, new_str, result};

mod driver;

use driver::{Connection, Driver, Params, Rows};

struct Pool {
    driver: Driver,
    source: String,
    slots: Arc<Semaphore>,
    idle: Mutex<Vec<Connection>>,
}

impl Pool {
    fn open(source: String, size: i64, postgres: bool) -> io::Result<Arc<Self>> {
        if !(1..=Semaphore::MAX_PERMITS as i64).contains(&size) {
            return Err(invalid("pool capacity is out of range"));
        }
        if !postgres && (source.is_empty() || source == ":memory:") && size != 1 {
            return Err(invalid(
                "temporary and in-memory SQLite pools require capacity one",
            ));
        }
        let driver = if postgres {
            Driver::postgres()?
        } else {
            Driver::sqlite()?
        };
        let connection = driver.connect(&source)?;
        Ok(Arc::new(Self {
            driver,
            source,
            slots: Arc::new(Semaphore::new(size as usize)),
            idle: Mutex::new(vec![connection]),
        }))
    }

    fn acquire(self: Arc<Self>) -> io::Result<Arc<Lease>> {
        let slots = Arc::clone(&self.slots);
        let permit = wait(async move { slots.acquire_owned().await.map_err(io::Error::other) })?;
        run_blocking(move || {
            let idle = self.idle.lock().unwrap().pop();
            let connection = match idle {
                Some(connection) => connection,
                None => self.driver.connect(&self.source)?,
            };
            Ok(Arc::new(Lease(Mutex::new(Some(Checkout {
                pool: self,
                connection,
                _permit: permit,
                transaction: None,
            })))))
        })
    }
}

struct Checkout {
    pool: Arc<Pool>,
    connection: Connection,
    _permit: OwnedSemaphorePermit,
    transaction: Option<Arc<()>>,
}

struct Lease(Mutex<Option<Checkout>>);

impl Lease {
    fn with_connection<T>(&self, f: impl FnOnce(&mut Checkout) -> io::Result<T>) -> io::Result<T> {
        let mut checkout = self.0.lock().unwrap();
        f(checkout
            .as_mut()
            .ok_or_else(|| invalid("connection has been released"))?)
    }

    fn begin(self: Arc<Self>) -> io::Result<Transaction> {
        let token = Arc::new(());
        self.with_connection(|slot| {
            if slot.transaction.is_some() || slot.connection.transaction_open() {
                return Err(invalid("a transaction is already active"));
            }
            slot.connection.query("BEGIN", &[])?;
            slot.transaction = Some(Arc::clone(&token));
            Ok(())
        })?;
        Ok(Transaction { lease: self, token })
    }

    fn release(&self) {
        if let Some(checkout) = self.0.lock().unwrap().take() {
            recycle(checkout);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(checkout) = self.0.get_mut().unwrap().take() {
            recycle(checkout);
        }
    }
}

fn recycle(checkout: Checkout) {
    if let Ok(runtime) = runtime() {
        runtime.spawn_blocking(move || {
            let Checkout {
                pool,
                mut connection,
                _permit: permit,
                ..
            } = checkout;
            if connection.recycle().is_ok() {
                pool.idle.lock().unwrap().push(connection);
            } else {
                drop(connection);
            }
            // Keep the slot occupied until the old transaction is cleaned up.
            drop(permit);
        });
    }
}

struct Transaction {
    lease: Arc<Lease>,
    token: Arc<()>,
}

fn in_transaction(slot: &Checkout, token: &Arc<()>) -> bool {
    slot.transaction
        .as_ref()
        .is_some_and(|active| Arc::ptr_eq(active, token))
}

fn finish(lease: &Lease, token: &Arc<()>, commit: bool) -> io::Result<()> {
    lease.with_connection(|slot| {
        if !in_transaction(slot, token) {
            return Err(invalid("transaction has ended"));
        }
        if commit && !slot.connection.can_commit() {
            return Err(invalid("transaction cannot commit"));
        }
        let sql = if commit { "COMMIT" } else { "ROLLBACK" };
        if slot.connection.transaction_open() {
            slot.connection.query(sql, &[])?;
        }
        slot.transaction = None;
        Ok(())
    })
}

impl Drop for Transaction {
    fn drop(&mut self) {
        let lease = Arc::clone(&self.lease);
        let token = Arc::clone(&self.token);
        // Finish before letting a later transaction on the same lease begin.
        let _ = run_blocking(move || finish(&lease, &token, false));
    }
}

impl Transaction {
    fn run<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T>
    where
        T: Send + 'static,
    {
        let (lease, token) = (Arc::clone(&self.lease), Arc::clone(&self.token));
        call(move || {
            lease.with_connection(|slot| {
                if !in_transaction(slot, &token) || !slot.connection.transaction_open() {
                    return Err(invalid("transaction has ended"));
                }
                work(&mut slot.connection)
            })
        })
    }
}

fn identifier(name: &str) -> io::Result<String> {
    let mut bytes = name.bytes();
    if name.len() > 63
        || !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(invalid("invalid database identifier"));
    }
    Ok(format!("\"{name}\""))
}

fn insert(
    conn: &mut Connection,
    table: &str,
    columns: &[String],
    values: &Params,
) -> io::Result<i64> {
    if columns.is_empty() || columns.len() != values.len() {
        return Err(invalid("insert requires a nonempty row"));
    }
    let table = identifier(table)?;
    let mut seen = HashSet::new();
    let columns = columns
        .iter()
        .map(|column| {
            if !seen.insert(column.to_ascii_lowercase()) {
                return Err(invalid("duplicate insert column"));
            }
            identifier(column)
        })
        .collect::<io::Result<Vec<_>>>()?
        .join(", ");
    let marker = conn.parameter_marker();
    let markers = (1..=values.len())
        .map(|index| format!("{marker}{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("INSERT INTO {table} ({columns}) VALUES ({markers}) RETURNING \"id\"");
    let rows = conn.query(&sql, values)?;
    let [row] = rows.as_slice() else {
        return Err(io::Error::other("insert did not return one ID"));
    };
    let [Some(id)] = row.as_slice() else {
        return Err(io::Error::other("insert did not return an ID"));
    };
    id.parse().map_err(io::Error::other)
}

enum Handle {
    Pool(Arc<Pool>),
    Lease(Arc<Lease>),
    Transaction(Transaction),
}

fn handle(value: Handle) -> i64 {
    alloc_typed(value).as_ptr() as i64
}

unsafe fn resource<'a>(ptr: i64) -> &'a Handle {
    unsafe { &*(ptr as *const Handle) }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

// Once dispatched, a synchronous native DB call must complete before we return.
// Cancellation can stop a checkout wait and prevents new work from starting.
fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (send, recv) = mpsc::sync_channel(1);
    runtime()?.spawn_blocking(move || {
        let _ = send.send(work());
    });
    loop {
        match recv.recv_timeout(Duration::from_millis(2)) {
            Ok(value) => return value,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("DB worker stopped"));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => crate::task::lend_network_worker(),
        }
    }
}

fn call<T: Send + 'static>(work: impl FnOnce() -> io::Result<T> + Send + 'static) -> io::Result<T> {
    if crate::task::avocet_task_current_cancelled() != 0 {
        return Err(io::ErrorKind::Interrupted.into());
    }
    run_blocking(work)
}

fn new_rows(rows: Rows) -> i64 {
    let rows: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let values: Vec<_> = row
                .into_iter()
                .map(|field| {
                    field
                        .as_deref()
                        .map_or(0, |s| avocet_tagged_new1(1, new_str(s)) as i64)
                })
                .collect();
            crate::core::new_list(&values) as i64
        })
        .collect();
    crate::core::new_list(&rows) as i64
}

unsafe fn query_input(sql: *const u8, params: *const u8) -> (String, Params) {
    let sql = unsafe { arg(sql) }.to_owned();
    let len = unsafe { avocet_list_len(params) };
    let params = (0..len)
        .map(|index| {
            let value = unsafe { avocet_list_get(params, index) };
            (value != 0).then(|| unsafe {
                let text = avocet_tagged_field(value as *const u8, 0) as *const u8;
                arg(text).to_owned()
            })
        })
        .collect();
    (sql, params)
}

/// Releases an owned DB handle.
///
/// # Safety
/// The pointer must be null or refer to a live owned DB handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_db_drop(ptr: *mut u8) {
    if let Some(ptr) = NonNull::new(ptr.cast::<Handle>()) {
        unsafe { drop_typed(ptr) };
    }
}

entry!(avocet_db_sqlite(path: *const u8, max: i64) {
    let path = unsafe { arg(path) }.to_owned();
    result("SQLite pool", call(move || Pool::open(path, max, false)), |pool| handle(Handle::Pool(pool))) as i64
});

entry!(avocet_db_postgres(dsn: *const u8, max: i64) {
    let dsn = unsafe { arg(dsn) }.to_owned();
    result("PostgreSQL pool", call(move || Pool::open(dsn, max, true)), |pool| handle(Handle::Pool(pool))) as i64
});

entry!(avocet_db_acquire(pool: i64) {
    let Handle::Pool(pool) = (unsafe { resource(pool) }) else { unreachable!() };
    result("acquire", Arc::clone(pool).acquire(), |lease| handle(Handle::Lease(lease))) as i64
});

/// # Safety
/// The word must represent a live, borrowed database connection handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_db_release(lease: i64) {
    let Handle::Lease(lease) = (unsafe { resource(lease) }) else {
        unreachable!()
    };
    lease.release();
}

entry!(avocet_db_begin(lease: i64) {
    let Handle::Lease(lease) = (unsafe { resource(lease) }) else { unreachable!() };
    let lease = Arc::clone(lease);
    result("begin", call(move || lease.begin()), |tx| handle(Handle::Transaction(tx))) as i64
});

entry!(avocet_db_conn_query(lease: i64, sql: *const u8, params: *const u8) {
    let Handle::Lease(lease) = (unsafe { resource(lease) }) else { unreachable!() };
    let lease = Arc::clone(lease);
    let (sql, params) = unsafe { query_input(sql, params) };
    let rows = call(move || lease.with_connection(|slot| {
        if slot.transaction.is_some() {
            return Err(invalid("use the active transaction handle"));
        }
        slot.connection.query(&sql, &params)
    }));
    result("query", rows, new_rows) as i64
});

entry!(avocet_db_tx_query(tx: i64, sql: *const u8, params: *const u8) {
    let Handle::Transaction(tx) = (unsafe { resource(tx) }) else { unreachable!() };
    let (sql, params) = unsafe { query_input(sql, params) };
    let rows = tx.run(move |conn| conn.query(&sql, &params));
    result("transaction query", rows, new_rows) as i64
});

entry!(avocet_db_insert(tx: i64, table: *const u8, columns: *const u8, values: *const u8) {
    let Handle::Transaction(tx) = (unsafe { resource(tx) }) else { unreachable!() };
    let (table, values) = unsafe { query_input(table, values) };
    let len = unsafe { avocet_list_len(columns) };
    let columns = (0..len).map(|i| {
        unsafe { arg(avocet_list_get(columns, i) as *const u8) }.to_owned()
    }).collect::<Vec<_>>();
    let id = tx.run(move |conn| insert(conn, &table, &columns, &values));
    result("insert", id, |id| id) as i64
});

entry!(avocet_db_commit(tx: i64) {
    let Handle::Transaction(tx) = (unsafe { resource(tx) }) else { unreachable!() };
    let (lease, token) = (Arc::clone(&tx.lease), Arc::clone(&tx.token));
    result("commit", call(move || finish(&lease, &token, true)), |()| 0) as i64
});

entry!(avocet_db_rollback(tx: i64) {
    let Handle::Transaction(tx) = (unsafe { resource(tx) }) else { unreachable!() };
    let (lease, token) = (Arc::clone(&tx.lease), Arc::clone(&tx.token));
    result("rollback", run_blocking(move || finish(&lease, &token, false)), |()| 0) as i64
});
