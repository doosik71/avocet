use std::future::Future;
use std::io;
use std::ptr::NonNull;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::Mutex;

use crate::alloc::{alloc_typed, drop_typed};
use crate::collections::{avocet_list_get, avocet_list_len};
use crate::sys::{arg, new_str, result};

pub(crate) mod http;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod tls;

const LIMIT: usize = 8 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(30);

pub(crate) fn runtime() -> io::Result<&'static Runtime> {
    static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|err| io::Error::other(err.clone()))
}

pub(crate) fn wait<T: Send + 'static>(
    operation: impl Future<Output = io::Result<T>> + Send + 'static,
) -> io::Result<T> {
    use mpsc::RecvTimeoutError;
    if crate::task::avocet_task_current_cancelled() != 0 {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let (send, recv) = mpsc::sync_channel(1);
    let job = runtime()?.spawn(async move {
        let response = tokio::time::timeout(DEADLINE, operation)
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
        let _ = send.send(response);
    });
    loop {
        match recv.recv_timeout(Duration::from_millis(2)) {
            Ok(response) => return response,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("network worker stopped"));
            }
            Err(RecvTimeoutError::Timeout) => {
                if crate::task::avocet_task_current_cancelled() != 0 {
                    job.abort();
                    let _ = recv.recv();
                    return Err(io::ErrorKind::Interrupted.into());
                }
                crate::task::lend_network_worker();
            }
        }
    }
}

trait SocketIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> SocketIo for T {}
type Socket = Box<dyn SocketIo>;

pub(crate) struct Stream {
    reader: Mutex<ReadHalf<Socket>>,
    writer: Mutex<WriteHalf<Socket>>,
}

pub(crate) enum Network {
    Stream(Arc<Stream>),
    Listener(Arc<TcpListener>),
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    TlsListener(Arc<TcpListener>, tokio_rustls::TlsAcceptor),
    HttpServer(Arc<http::Server>),
    Request(Arc<http::Request>),
}

pub(crate) fn handle(value: Network) -> i64 {
    alloc_typed(value).as_ptr() as i64
}

// The compiler passes a borrowed, typed handle for the entire runtime call.
pub(crate) unsafe fn resource<'a>(ptr: i64) -> &'a Network {
    unsafe { &*(ptr as *const Network) }
}

/// Releases an owned reference to a networking handle.
///
/// # Safety
/// A non-null pointer must be an owned reference to a live Avocet network handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_net_drop(ptr: *mut u8) {
    if let Some(ptr) = NonNull::new(ptr.cast::<Network>()) {
        unsafe { drop_typed(ptr) };
    }
}

fn stream(socket: Socket) -> Network {
    let (reader, writer) = tokio::io::split(socket);
    Network::Stream(Arc::new(Stream {
        reader: Mutex::new(reader),
        writer: Mutex::new(writer),
    }))
}

pub(crate) fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(crate) fn protocol_error(err: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) fn unsupported_tls() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "TLS is available on x86-64 and ARM64 hosts",
    )
}

macro_rules! entry {
    ($name:ident($($arg:ident : $ty:ty),*) $body:block) => {
        /// # Safety
        /// Pointer arguments and handle words must refer to live Avocet values of the declared type.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($arg: $ty),*) -> i64 $body
    };
}
pub(crate) use entry;

entry!(avocet_net_connect(address: *const u8) {
    let address = unsafe { arg(address) }.to_owned();
    result("connect", wait(async move {
        Ok(stream(Box::new(TcpStream::connect(address).await?)))
    }), handle) as i64
});

entry!(avocet_net_listen(address: *const u8) {
    let address = unsafe { arg(address) }.to_owned();
    result("listen", wait(async move {
        Ok(Network::Listener(Arc::new(TcpListener::bind(address).await?)))
    }), handle) as i64
});

entry!(avocet_net_connect_tls(address: *const u8, name: *const u8, ca_file: *const u8) {
    let address = unsafe { arg(address) }.to_owned();
    let name = unsafe { arg(name) }.to_owned();
    let ca_file = unsafe { arg(ca_file) }.to_owned();
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let response = wait(async move {
        let config = tls::client(&ca_file, &[]).await?;
        let tcp = TcpStream::connect(address).await?;
        Ok(stream(Box::new(tls::connect(config, tcp, name).await?)))
    });
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let response = { let _ = (address, name, ca_file); Err(unsupported_tls()) };
    result("TLS connect", response, handle) as i64
});

entry!(avocet_net_listen_tls(address: *const u8, cert: *const u8, key: *const u8) {
    let address = unsafe { arg(address) }.to_owned();
    let cert = unsafe { arg(cert) }.to_owned();
    let key = unsafe { arg(key) }.to_owned();
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let response = wait(async move {
        let acceptor = tls::server(&cert, &key, &[]).await?;
        Ok(Network::TlsListener(Arc::new(TcpListener::bind(address).await?), acceptor))
    });
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let response = { let _ = (address, cert, key); Err(unsupported_tls()) };
    result("TLS listen", response, handle) as i64
});

entry!(avocet_net_accept(listener: i64) {
    let response = match unsafe { resource(listener) } {
        Network::Listener(listener) => {
            let listener = Arc::clone(listener);
            wait(async move { Ok(stream(Box::new(listener.accept().await?.0))) })
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        Network::TlsListener(listener, acceptor) => {
            let (listener, acceptor) = (Arc::clone(listener), acceptor.clone());
            wait(async move {
                let (socket, _) = listener.accept().await?;
                Ok(stream(Box::new(acceptor.accept(socket).await?)))
            })
        }
        _ => Err(invalid("expected a TCP or TLS listener")),
    };
    result("accept", response, handle) as i64
});

entry!(avocet_net_address(listener: i64) {
    let addr = match unsafe { resource(listener) } {
        Network::Listener(listener) => listener.local_addr(),
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        Network::TlsListener(listener, _) => listener.local_addr(),
        Network::HttpServer(server) => Ok(server.address),
        _ => Err(invalid("expected a listener")),
    };
    result("local address", addr, |addr| new_str(&addr.to_string())) as i64
});

entry!(avocet_net_read(value: i64, size: i64) {
    let operation = match (unsafe { resource(value) }, usize::try_from(size)) {
        (Network::Stream(socket), Ok(size)) if size <= LIMIT => {
            let socket = Arc::clone(socket);
            wait(async move {
                let mut bytes = vec![0; size];
                let count = socket.reader.lock().await.read(&mut bytes).await?;
                bytes.truncate(count);
                Ok(bytes)
            })
        }
        _ => Err(invalid("read size must be between 0 and 8388608 bytes")),
    };
    result("read", operation, |bytes| {
        crate::core::new_list(&bytes.into_iter().map(i64::from).collect::<Vec<_>>()) as i64
    }) as i64
});

entry!(avocet_net_write(value: i64, bytes: *const u8) {
    let response = (|| {
        let count = unsafe { avocet_list_len(bytes) };
        if count > LIMIT as i64 {
            return Err(invalid("write exceeds 8388608 bytes"));
        }
        let bytes = (0..count).map(|i| {
            u8::try_from(unsafe { avocet_list_get(bytes, i) }).map_err(|_| invalid("expected byte in 0 through 255"))
        }).collect::<io::Result<Vec<u8>>>()?;
        let Network::Stream(socket) = (unsafe { resource(value) }) else {
            return Err(invalid("expected a connected socket"));
        };
        let socket = Arc::clone(socket);
        wait(async move { socket.writer.lock().await.write_all(&bytes).await })
    })();
    result("write", response, |()| 0) as i64
});
