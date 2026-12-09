//! LSP 3.17 JSON-RPC framing (`Content-Length`), URI conversion, and UTF-16 position helpers.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use avocet_diag::{ByteSpan, SourceFile};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 0-based LSP position (`line`, UTF-16 `character`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

/// 0-based LSP range.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

impl LspRange {
    pub fn overlaps(self, other: Self) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

/// Reads one `Content-Length`-framed LSP JSON-RPC message from `reader`.
///
/// Returns `Ok(None)` cleanly at EOF.
pub fn read_lsp_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();

    loop {
        header_line.clear();
        let n = reader.read_line(&mut header_line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = header_line.trim();
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((key, val)) = trimmed.split_once(':')
            && key.trim().eq_ignore_ascii_case("content-length")
        {
            let len = val.trim().parse::<usize>().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid Content-Length header: {e}"),
                )
            })?;
            content_length = Some(len);
        }
    }

    let len = content_length.unwrap_or(0);
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let msg: Value = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {e}")))?;
    Ok(Some(msg))
}

/// Writes one `Content-Length`-framed LSP JSON-RPC message to `writer`.
pub fn write_lsp_message<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let body = serde_json::to_string(msg).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body)?;
    writer.flush()
}

pub fn json_rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

pub fn json_rpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

pub fn json_rpc_notification(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params
    })
}

/// Converts a `file://` URI into a normalized forward-slash path string (Windows & Unix safe).
pub fn uri_to_normalized_path(uri: &str) -> String {
    let raw = if let Some(rest) = uri.strip_prefix("file:///") {
        let decoded = percent_decode(rest);
        // Windows drive letter URI: `file:///D:/path` or `file:///d%3A/path`
        let bytes = decoded.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            decoded
        } else {
            format!("/{decoded}")
        }
    } else if let Some(rest) = uri.strip_prefix("file://") {
        percent_decode(rest)
    } else {
        uri.to_string()
    };
    let mut norm = raw.replace('\\', "/");
    // One key per file: VS Code sends `e:/…`, canonical paths read `E:/…`.
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_uppercase() && bytes[1] == b':' {
        norm[..1].make_ascii_lowercase();
    }
    norm
}

/// The key the server files `path` under (the same key its `file://` URI gives).
pub fn path_to_key(path: &Path) -> String {
    uri_to_normalized_path(&path_to_uri(path))
}

/// Converts a `file://` URI into a local [`PathBuf`].
pub fn uri_to_path_buf(uri: &str) -> PathBuf {
    PathBuf::from(uri_to_normalized_path(uri))
}

/// Converts a filesystem path into a canonical `file:///` URI.
pub fn path_to_uri(path: &Path) -> String {
    let norm = path.to_string_lossy().replace('\\', "/");
    if norm.starts_with("file://") {
        return norm;
    }
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        format!("file:///{}", encode_uri_path(&norm))
    } else if norm.starts_with('/') {
        format!("file://{}", encode_uri_path(&norm))
    } else {
        format!("file:///{}", encode_uri_path(&norm))
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_uri_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b == b' ' {
            out.push_str("%20");
        } else {
            out.push(b as char);
        }
    }
    out
}

/// Converts a 1-based `(line, char_col)` from `avocet-diag` into a 0-based UTF-16 [`LspPosition`].
pub fn one_based_to_lsp_pos(source: &SourceFile, line_1: usize, col_1: usize) -> LspPosition {
    let line_text = source.line_text(line_1);
    let target_chars = col_1.saturating_sub(1);
    let utf16_col: usize = line_text
        .chars()
        .take(target_chars)
        .map(char::len_utf16)
        .sum();
    LspPosition {
        line: line_1.saturating_sub(1) as u32,
        character: utf16_col as u32,
    }
}

/// Converts a [`ByteSpan`] in `source` into a 0-based UTF-16 [`LspRange`].
pub fn byte_span_to_lsp_range(source: &SourceFile, span: ByteSpan) -> LspRange {
    let s = source.line_col(span.start);
    let e = source.line_col(span.end);
    LspRange {
        start: one_based_to_lsp_pos(source, s.line, s.col),
        end: one_based_to_lsp_pos(source, e.line, e.col),
    }
}

/// Converts a 0-based UTF-16 [`LspPosition`] into a byte offset inside `source.content()`.
pub fn lsp_pos_to_byte_offset(source: &SourceFile, pos: LspPosition) -> usize {
    let target_line_1 = pos.line as usize + 1;
    let content = source.content();

    // Find start byte of `target_line_1`.
    let mut line = 1usize;
    let mut line_start = 0usize;
    if target_line_1 > 1 {
        for (idx, b) in content.bytes().enumerate() {
            if b == b'\n' {
                line += 1;
                if line == target_line_1 {
                    line_start = idx + 1;
                    break;
                }
            }
        }
        if line < target_line_1 {
            return content.len();
        }
    }

    let line_text = source.line_text(target_line_1);
    let mut utf16_seen = 0u32;
    let mut byte_in_line = 0usize;
    for ch in line_text.chars() {
        if utf16_seen >= pos.character {
            break;
        }
        utf16_seen += ch.len_utf16() as u32;
        byte_in_line += ch.len_utf8();
    }
    (line_start + byte_in_line).min(content.len())
}

/// Full-document LSP range covering all lines of `text`.
pub fn full_document_range(text: &str) -> LspRange {
    let source = SourceFile::new("<doc>", text);
    let last_line = source.line_count().max(1);
    let last_len_utf16: usize = source
        .line_text(last_line)
        .chars()
        .map(char::len_utf16)
        .sum();
    LspRange {
        start: LspPosition {
            line: 0,
            character: 0,
        },
        end: LspPosition {
            line: last_line.saturating_sub(1) as u32,
            character: last_len_utf16 as u32,
        },
    }
}
