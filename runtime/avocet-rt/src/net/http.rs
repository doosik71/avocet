use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Response, StatusCode, Uri, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};

use super::{
    DEADLINE, LIMIT, Network, Socket, entry, handle, invalid, protocol_error, resource, wait,
};
use crate::sys::{arg, new_str, result};

type Body = Full<Bytes>;
type Reply = Response<Body>;

struct AbortOnDrop(AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct Server {
    pub(super) address: SocketAddr,
    requests: tokio::sync::Mutex<mpsc::Receiver<Arc<Request>>>,
    _listener: AbortOnDrop,
}

pub(crate) struct Request {
    method: String,
    target: String,
    body: String,
    protocol: &'static str,
    respond: Mutex<Option<oneshot::Sender<Reply>>>,
}

async fn body_text(body: Incoming) -> io::Result<String> {
    let bytes = Limited::new(body, LIMIT)
        .collect()
        .await
        .map_err(protocol_error)?
        .to_bytes();
    String::from_utf8(bytes.to_vec()).map_err(protocol_error)
}

async fn request(
    method: String,
    url: String,
    text: String,
    ca_file: String,
    prior_h2: bool,
) -> io::Result<(i64, String)> {
    let uri = url.parse::<Uri>().map_err(protocol_error)?;
    let scheme = uri
        .scheme_str()
        .filter(|s| matches!(*s, "http" | "https"))
        .ok_or_else(|| invalid("expected an absolute http:// or https:// URL"))?;
    let host = uri.host().ok_or_else(|| invalid("missing URL hostname"))?;
    let authority = uri
        .authority()
        .ok_or_else(|| invalid("missing URL authority"))?;
    if authority.as_str().contains('@') || prior_h2 && scheme != "http" {
        return Err(invalid(
            "invalid URL authority or HTTP/2 prior knowledge scheme",
        ));
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = match uri.port_u16() {
        Some(port) => port,
        // The parsed host still includes IPv6 brackets. Any remaining suffix
        // in the authority is an explicit port that failed to parse.
        None if authority.as_str() != host => return Err(invalid("invalid URL port")),
        None => default_port,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let method = method.parse::<Method>().map_err(protocol_error)?;
    if text.len() > LIMIT {
        return Err(invalid("request body exceeds 8388608 bytes"));
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    if scheme == "https" {
        return Err(super::unsupported_tls());
    }
    let tcp = TcpStream::connect((host, port)).await?;
    let (socket, h2): (Socket, bool) = if scheme == "https" {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let config = super::tls::client(&ca_file, &[b"h2", b"http/1.1"]).await?;
            let tls = super::tls::connect(config, tcp, host.to_owned()).await?;
            let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
            (Box::new(tls), h2)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = ca_file;
            return Err(super::unsupported_tls());
        }
    } else {
        (Box::new(tcp), prior_h2)
    };
    let mut builder = hyper::Request::builder().method(method);
    if h2 {
        builder = builder.uri(uri).version(Version::HTTP_2);
    } else {
        builder = builder
            .header(hyper::header::HOST, authority.as_str())
            .uri(uri.path_and_query().map_or("/", |pq| pq.as_str()))
            .version(Version::HTTP_11);
    }
    let request = builder
        .body(Full::new(Bytes::from(text)))
        .map_err(protocol_error)?;
    let io = TokioIo::new(socket);
    let (response, _connection) = if h2 {
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
                .await
                .map_err(protocol_error)?;
        let driver = AbortOnDrop(tokio::spawn(connection).abort_handle());
        (
            sender.send_request(request).await.map_err(protocol_error)?,
            driver,
        )
    } else {
        let (mut sender, connection) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(protocol_error)?;
        let driver = AbortOnDrop(tokio::spawn(connection).abort_handle());
        (
            sender.send_request(request).await.map_err(protocol_error)?,
            driver,
        )
    };
    let status = i64::from(response.status().as_u16());
    Ok((status, body_text(response.into_body()).await?))
}

pub(crate) fn get(url: String) -> io::Result<String> {
    wait(async move {
        let (status, body) =
            request("GET".into(), url, String::new(), String::new(), false).await?;
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(protocol_error(format_args!("HTTP status {status}")))
        }
    })
}

fn reply(status: StatusCode, text: impl Into<Bytes>) -> Reply {
    let mut reply = Response::new(Full::new(text.into()));
    *reply.status_mut() = status;
    reply.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    reply
}

async fn dispatch(
    input: hyper::Request<Incoming>,
    send: mpsc::Sender<Arc<Request>>,
) -> Result<Reply, Infallible> {
    let (parts, incoming) = input.into_parts();
    let response = async move {
        let body = match body_text(incoming).await {
            Ok(body) => body,
            Err(_) => {
                return reply(
                    StatusCode::BAD_REQUEST,
                    "invalid or oversized UTF-8 request body",
                );
            }
        };
        let (respond, receive) = oneshot::channel();
        let request = Request {
            method: parts.method.to_string(),
            target: parts
                .uri
                .path_and_query()
                .map_or("/", |uri| uri.as_str())
                .to_owned(),
            protocol: if parts.version == Version::HTTP_2 {
                "HTTP/2"
            } else {
                "HTTP/1.1"
            },
            body,
            respond: Mutex::new(Some(respond)),
        };
        if send.send(Arc::new(request)).await.is_err() {
            return reply(StatusCode::SERVICE_UNAVAILABLE, "server closed");
        }
        receive
            .await
            .unwrap_or_else(|_| reply(StatusCode::SERVICE_UNAVAILABLE, "request dropped"))
    };
    Ok(tokio::time::timeout(DEADLINE, response)
        .await
        .unwrap_or_else(|_| reply(StatusCode::GATEWAY_TIMEOUT, "request timed out")))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
type TlsListener = Option<tokio_rustls::TlsAcceptor>;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[derive(Clone, Default)]
struct TlsListener;

async fn listen(address: String, tls: TlsListener) -> io::Result<Network> {
    let listener = TcpListener::bind(address).await?;
    let address = listener.local_addr()?;
    let (send, requests) = mpsc::channel(32);
    let driver = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept(), if connections.len() < 128 => {
                    let Ok((socket, _)) = accepted else { break };
                    let send = send.clone();
                    let tls = tls.clone();
                    connections.spawn(async move {
                        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
                        let socket: Socket = if let Some(tls) = tls {
                            match tokio::time::timeout(DEADLINE, tls.accept(socket)).await {
                                Ok(Ok(socket)) => Box::new(socket),
                                _ => return,
                            }
                        } else {
                            Box::new(socket)
                        };
                        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
                        let socket: Socket = { let _ = tls; Box::new(socket) };
                        let service = hyper::service::service_fn(move |input| dispatch(input, send.clone()));
                        let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(socket), service).await;
                    });
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    });
    Ok(Network::HttpServer(Arc::new(Server {
        address,
        requests: tokio::sync::Mutex::new(requests),
        _listener: AbortOnDrop(driver.abort_handle()),
    })))
}

entry!(avocet_http_get_text(url: *const u8) {
    result("GET", get(unsafe { arg(url) }.to_owned()), |body| new_str(&body)) as i64
});

entry!(avocet_http_get_json(url: *const u8, layout: *const u8) {
    let body = get(unsafe { arg(url) }.to_owned());
    let value = body.and_then(|text| {
        unsafe { crate::json::decode(text.as_bytes(), layout) }.map_err(protocol_error)
    });
    result("GET JSON", value, |word| word) as i64
});

entry!(avocet_http_request(method: *const u8, url: *const u8, body: *const u8) {
    unsafe { avocet_http_request_with_options(method, url, body, std::ptr::null(), 0) }
});

entry!(avocet_http_request_with_options(method: *const u8, url: *const u8, body: *const u8, ca: *const u8, h2: i64) {
    let (method, url, body, ca) = unsafe { (arg(method).to_owned(), arg(url).to_owned(), arg(body).to_owned(), arg(ca).to_owned()) };
    result("HTTP request", wait(request(method, url, body, ca, h2 != 0)), |(status, body)| {
        let tuple = crate::alloc::avocet_alloc(16, 8).cast::<i64>();
        unsafe {
            tuple.write(status);
            tuple.add(1).write(new_str(&body));
        }
        tuple as i64
    }) as i64
});

entry!(avocet_http_listen(address: *const u8) {
    let address = unsafe { arg(address) }.to_owned();
    result("HTTP listen", wait(listen(address, TlsListener::default())), handle) as i64
});

entry!(avocet_http_address(server: i64) {
    unsafe { super::avocet_net_address(server) }
});

entry!(avocet_http_listen_tls(address: *const u8, cert: *const u8, key: *const u8) {
    let (address, cert, key) = unsafe { (arg(address).to_owned(), arg(cert).to_owned(), arg(key).to_owned()) };
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let value = wait(async move {
        let tls = super::tls::server(&cert, &key, &[b"h2", b"http/1.1"]).await?;
        listen(address, Some(tls)).await
    });
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let value = { let _ = (address, cert, key); Err(super::unsupported_tls()) };
    result("HTTPS listen", value, handle) as i64
});

entry!(avocet_http_accept(server: i64) {
    let Network::HttpServer(server) = (unsafe { resource(server) }) else {
        return result("HTTP accept", Err(invalid("expected HTTP server")), handle) as i64;
    };
    let server = Arc::clone(server);
    result("HTTP accept", wait(async move {
        loop {
            let request = server.requests.lock().await.recv().await
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "server closed"))?;
            if request.respond.lock().unwrap().as_ref().is_some_and(|reply| !reply.is_closed()) {
                return Ok(Network::Request(request));
            }
        }
    }), handle) as i64
});

entry!(avocet_http_method(request: i64) {
    let Network::Request(request) = (unsafe { resource(request) }) else { unreachable!() };
    new_str(&request.method)
});

entry!(avocet_http_target(request: i64) {
    let Network::Request(request) = (unsafe { resource(request) }) else { unreachable!() };
    new_str(&request.target)
});

entry!(avocet_http_body(request: i64) {
    let Network::Request(request) = (unsafe { resource(request) }) else { unreachable!() };
    new_str(&request.body)
});

entry!(avocet_http_protocol(request: i64) {
    let Network::Request(request) = (unsafe { resource(request) }) else { unreachable!() };
    new_str(request.protocol)
});

entry!(avocet_http_respond(request: i64, status: i64, body: *const u8) {
    let value = (|| {
        let Network::Request(request) = (unsafe { resource(request) }) else {
            return Err(invalid("expected HTTP request"));
        };
        let status = u16::try_from(status).ok().and_then(|s| StatusCode::from_u16(s).ok())
            .filter(|s| (200..600).contains(&s.as_u16()))
            .ok_or_else(|| invalid("expected final HTTP status in 200 through 599"))?;
        let body = unsafe { arg(body) };
        if body.len() > LIMIT {
            return Err(invalid("response exceeds 8388608 bytes"));
        }
        if !body.is_empty() && matches!(status.as_u16(), 204 | 205 | 304) {
            return Err(invalid("this status requires an empty response body"));
        }
        let sender = request.respond.lock().unwrap().take()
            .ok_or_else(|| invalid("request already answered"))?;
        sender.send(reply(status, Bytes::copy_from_slice(body.as_bytes())))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "request no longer active"))
    })();
    result("HTTP response", value, |()| 0) as i64
});
