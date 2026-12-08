//! Streamable HTTP transport for the built-in Avocet MCP server (RFC-0002 §2 — Week 34).
//!
//! Zero external HTTP crate dependencies (built directly on `std::net::TcpListener`):
//! - `POST /mcp`: JSON-RPC 2.0 single or batch messages; responds with `application/json`
//!   or Server-Sent Events (`text/event-stream`) based on the client's `Accept` header,
//!   returns `202 Accepted` for notifications, and manages `Mcp-Session-Id` headers.
//! - `GET /mcp`: SSE (`text/event-stream`) live diagnostics snapshot stream.
//! - `DELETE /mcp`: Terminates an active `Mcp-Session-Id` session (`204 No Content`).
//! - `OPTIONS /mcp`: CORS preflight (`204 No Content`).
//! - `GET /health`: Lightweight readiness probe (`200 OK`).

use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

use crate::server::McpServer;

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Handle to a running background Streamable HTTP MCP server (for tests and embedded use).
pub struct HttpServerHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl HttpServerHandle {
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Poke the listener once so a blocking accept wakes up immediately.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50));
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HttpServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct SharedHttpState {
    server: McpServer,
    sessions: HashSet<String>,
}

/// Runs the Streamable HTTP MCP server synchronously on `bind_addr` (e.g. `"127.0.0.1:8765"`).
pub fn serve_http_blocking(server: McpServer, bind_addr: &str) -> io::Result<()> {
    let listener = TcpListener::bind(bind_addr)?;
    let state = Arc::new(Mutex::new(SharedHttpState {
        server,
        sessions: HashSet::new(),
    }));
    let stop = Arc::new(AtomicBool::new(false));
    accept_loop(listener, state, stop);
    Ok(())
}

/// Spawns a Streamable HTTP MCP server on a background thread (supports `"127.0.0.1:0"`).
pub fn spawn_http(server: McpServer, bind_addr: &str) -> io::Result<HttpServerHandle> {
    let listener = TcpListener::bind(bind_addr)?;
    let addr = listener.local_addr()?;
    let state = Arc::new(Mutex::new(SharedHttpState {
        server,
        sessions: HashSet::new(),
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);

    let join = thread::spawn(move || {
        accept_loop(listener, state, stop_clone);
    });

    Ok(HttpServerHandle {
        addr,
        stop,
        join: Some(join),
    })
}

fn accept_loop(listener: TcpListener, state: Arc<Mutex<SharedHttpState>>, stop: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(false);
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(mut stream) = stream {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            handle_connection(&mut stream, &state);
        }
    }
}

fn handle_connection(stream: &mut TcpStream, state: &Arc<Mutex<SharedHttpState>>) {
    let Some(req) = read_http_request(stream) else {
        return;
    };

    let path_only = req.path.split('?').next().unwrap_or(&req.path);

    if path_only == "/health" && req.method == "GET" {
        let body = json!({
            "status": "ok",
            "server": "avocet-mcp",
            "version": env!("CARGO_PKG_VERSION"),
            "transport": "streamable-http"
        })
        .to_string();
        let _ = write_http_response(stream, 200, "OK", "application/json", None, body.as_bytes());
        return;
    }

    if path_only != "/mcp" {
        let body = r#"{"error":"Not Found; MCP endpoint is /mcp"}"#;
        let _ = write_http_response(
            stream,
            404,
            "Not Found",
            "application/json",
            None,
            body.as_bytes(),
        );
        return;
    }

    match req.method.as_str() {
        "OPTIONS" => {
            let _ = write_cors_preflight(stream);
        }
        "DELETE" => {
            let sid = req.header("Mcp-Session-Id").map(str::to_string);
            let mut guard = state.lock().expect("http state lock");
            if let Some(session_id) = sid {
                if guard.sessions.remove(&session_id) {
                    let _ = write_http_response(stream, 204, "No Content", "text/plain", None, &[]);
                } else {
                    let _ = write_http_response(
                        stream,
                        404,
                        "Not Found",
                        "application/json",
                        None,
                        br#"{"error":"Unknown Mcp-Session-Id"}"#,
                    );
                }
            } else {
                let _ = write_http_response(
                    stream,
                    400,
                    "Bad Request",
                    "application/json",
                    None,
                    br#"{"error":"Missing Mcp-Session-Id header"}"#,
                );
            }
        }
        "GET" => {
            let accept = req.header("Accept").unwrap_or("");
            if !accept.contains("text/event-stream") {
                let _ = write_http_response(
                    stream,
                    405,
                    "Method Not Allowed",
                    "application/json",
                    None,
                    br#"{"error":"GET /mcp requires Accept: text/event-stream"}"#,
                );
                return;
            }
            let session_hdr = req.header("Mcp-Session-Id").map(str::to_string);
            let mut guard = state.lock().expect("http state lock");
            if let Some(sid) = &session_hdr
                && !guard.sessions.contains(sid)
            {
                let _ = write_http_response(
                    stream,
                    404,
                    "Not Found",
                    "application/json",
                    None,
                    br#"{"error":"Unknown Mcp-Session-Id"}"#,
                );
                return;
            }
            let live = guard.server.live_diagnostics_snapshot();
            drop(guard);

            let sse_payload = format!(
                "event: diagnostics\ndata: {}\n\n",
                serde_json::to_string(&live).unwrap_or_default()
            );
            let _ = write_http_response(
                stream,
                200,
                "OK",
                "text/event-stream; charset=utf-8",
                session_hdr.as_deref(),
                sse_payload.as_bytes(),
            );
        }
        "POST" => {
            handle_post_mcp(stream, &req, state);
        }
        _ => {
            let _ = write_http_response(
                stream,
                405,
                "Method Not Allowed",
                "application/json",
                None,
                br#"{"error":"Method not allowed"}"#,
            );
        }
    }
}

fn handle_post_mcp(stream: &mut TcpStream, req: &HttpRequest, state: &Arc<Mutex<SharedHttpState>>) {
    let parsed: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(err) => {
            let err_json = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": format!("Parse error: {err}") }
            })
            .to_string();
            let _ = write_http_response(
                stream,
                400,
                "Bad Request",
                "application/json",
                None,
                err_json.as_bytes(),
            );
            return;
        }
    };

    let incoming_sid = req.header("Mcp-Session-Id").map(str::to_string);
    let accept = req.header("Accept").unwrap_or("application/json");
    let wants_sse = accept.contains("text/event-stream") && !accept.starts_with("application/json");

    let mut guard = state.lock().expect("http state lock");

    // Validate existing session ID if provided on a non-initialize call.
    let is_initialize = parsed.get("method").and_then(Value::as_str) == Some("initialize");
    if let Some(sid) = &incoming_sid
        && !is_initialize
        && !guard.sessions.contains(sid)
    {
        let _ = write_http_response(
            stream,
            404,
            "Not Found",
            "application/json",
            None,
            br#"{"error":"Session not found or terminated"}"#,
        );
        return;
    }

    let response_sid = if is_initialize {
        let new_sid = format!(
            "avocet-sess-{}-{}",
            std::process::id(),
            SESSION_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        guard.sessions.insert(new_sid.clone());
        Some(new_sid)
    } else {
        incoming_sid
    };

    // Handle JSON-RPC batch arrays as well as single objects.
    let replies: Vec<Value> = if let Some(arr) = parsed.as_array() {
        arr.iter()
            .filter_map(|msg| guard.server.handle_request(msg))
            .collect()
    } else if let Some(reply) = guard.server.handle_request(&parsed) {
        vec![reply]
    } else {
        Vec::new()
    };
    drop(guard);

    // Pure notifications yield 202 Accepted with empty body per MCP Streamable HTTP spec.
    if replies.is_empty() {
        let _ = write_http_response(
            stream,
            202,
            "Accepted",
            "application/json",
            response_sid.as_deref(),
            &[],
        );
        return;
    }

    if wants_sse {
        let mut sse = String::new();
        for reply in &replies {
            sse.push_str("event: message\ndata: ");
            sse.push_str(&serde_json::to_string(reply).unwrap_or_default());
            sse.push_str("\n\n");
        }
        let _ = write_http_response(
            stream,
            200,
            "OK",
            "text/event-stream; charset=utf-8",
            response_sid.as_deref(),
            sse.as_bytes(),
        );
    } else {
        let body = if parsed.is_array() {
            serde_json::to_string(&replies).unwrap_or_default()
        } else {
            serde_json::to_string(&replies[0]).unwrap_or_default()
        };
        let _ = write_http_response(
            stream,
            200,
            "OK",
            "application/json",
            response_sid.as_deref(),
            body.as_bytes(),
        );
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    // Cap single MCP JSON-RPC payload at 32 MiB to prevent unbounded allocation.
    if content_length > 32 * 1024 * 1024 {
        return None;
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).ok()?;
    }

    Some(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    session_id: Option<&str>,
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Expose-Headers: Mcp-Session-Id\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(sid) = session_id {
        head.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn write_cors_preflight(stream: &mut TcpStream) -> io::Result<()> {
    let head = concat!(
        "HTTP/1.1 204 No Content\r\n",
        "Access-Control-Allow-Origin: *\r\n",
        "Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\n",
        "Access-Control-Allow-Headers: Content-Type, Accept, Mcp-Session-Id\r\n",
        "Access-Control-Expose-Headers: Mcp-Session-Id\r\n",
        "Content-Length: 0\r\n",
        "Connection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    stream.flush()
}
