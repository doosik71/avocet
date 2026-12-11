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
    let path = uri_to_path_string(uri);
    normalized_path_key(Path::new(&path))
}

/// The key the server files `path` under (the same key its `file://` URI gives).
pub fn path_to_key(path: &Path) -> String {
    uri_to_normalized_path(&path_to_uri(path))
}

/// Converts a `file://` URI into a local [`PathBuf`].
pub fn uri_to_path_buf(uri: &str) -> PathBuf {
    normalized_fs_path(Path::new(&uri_to_path_string(uri)))
}

/// Converts a filesystem path into a canonical `file:///` URI.
pub fn path_to_uri(path: &Path) -> String {
    let path = normalized_fs_path(path);
    let norm = path.to_string_lossy().replace('\\', "/");
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        format!("file:///{}", encode_uri_path(&norm))
    } else if let Some(unc) = norm.strip_prefix("//") {
        format!("file://{}", encode_uri_path(unc))
    } else if norm.starts_with('/') {
        format!("file://{}", encode_uri_path(&norm))
    } else {
        format!("file:///{}", encode_uri_path(&norm))
    }
}

fn uri_to_path_string(uri: &str) -> String {
    let raw = if let Some(rest) = uri.strip_prefix("file:///") {
        let decoded = percent_decode(rest);
        // A drive URI has no leading slash in a native Windows path.
        let bytes = decoded.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            decoded
        } else {
            format!("/{decoded}")
        }
    } else if let Some(rest) = uri.strip_prefix("file://localhost/") {
        let decoded = percent_decode(rest);
        if decoded.as_bytes().get(1) == Some(&b':') {
            decoded
        } else {
            format!("/{decoded}")
        }
    } else if let Some(rest) = uri.strip_prefix("file://") {
        // The authority is a UNC host (file://server/share/path).
        format!("//{}", percent_decode(rest))
    } else {
        percent_decode(uri)
    };
    strip_windows_extended_prefix(&raw).replace('\\', "/")
}

/// Produces a stable filesystem path for disk access and file identity. Existing paths are
/// canonicalized so symlink aliases, Windows 8.3 names, and extended-length prefixes resolve
/// to the same path. Missing/unsaved paths retain a lexical absolute form.
fn normalized_fs_path(path: &Path) -> PathBuf {
    let path = strip_extended_path(path);
    #[cfg(windows)]
    if path.has_root()
        && !matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        )
    {
        // Keep root-relative virtual paths intact. They occur in platform-neutral LSP
        // fixtures; real Windows file URIs carry a drive prefix.
        return path;
    }
    let lexical = lexical_absolute(&path);
    let mut existing = lexical.as_path();
    let mut suffix = Vec::new();
    let canonical = loop {
        if let Ok(canonical) = dunce::canonicalize(existing) {
            break Some((canonical, suffix));
        }
        let Some(name) = existing.file_name() else {
            break None;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break None;
        };
        existing = parent;
    };
    let path = canonical.map_or(lexical, |(mut base, suffix)| {
        for component in suffix.iter().rev() {
            base.push(component);
        }
        base
    });
    strip_extended_path(&path)
}

fn normalized_path_key(path: &Path) -> String {
    let mut key = normalized_fs_path(path)
        .to_string_lossy()
        .replace('\\', "/");
    // Windows paths are case-insensitive; lowercase only the drive letter to preserve the
    // existing key convention and the case of valid case-sensitive Unix paths.
    let bytes = key.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        key[..1].make_ascii_lowercase();
    }
    key
}

fn strip_windows_extended_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{rest}")
    } else {
        path.strip_prefix("\\\\?\\").unwrap_or(path).to_string()
    }
}

fn strip_extended_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut result = PathBuf::new();
    for component in absolute.components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    result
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
        if b.is_ascii_alphanumeric() || b"/-._~:".contains(&b) {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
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

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn file_uri_round_trip_escapes_and_decodes_path_bytes() {
        let dir = std::env::temp_dir().join("avocet uri # ü");
        let path = dir.join("a%b.avo");
        let uri = path_to_uri(&path);
        assert!(uri.contains("%20"));
        assert!(uri.contains("%23"));
        assert!(uri.contains("%25"));
        assert!(uri.contains("%C3%BC"));
        assert_eq!(uri_to_path_buf(&uri), normalized_fs_path(&path));
    }

    #[test]
    fn drive_uris_accept_escaped_colons_and_unc_uris_keep_the_authority() {
        assert_eq!(
            uri_to_path_string("file:///c%3A/Users/Runner/project.avo"),
            "c:/Users/Runner/project.avo"
        );
        assert_eq!(
            uri_to_path_string("file://server/share/project.avo"),
            "//server/share/project.avo"
        );
        #[cfg(windows)]
        assert_eq!(
            path_to_uri(Path::new(r"\\server\share\project.avo")),
            "file://server/share/project.avo"
        );
    }

    #[cfg(windows)]
    #[test]
    #[allow(unsafe_code)]
    fn short_long_and_extended_windows_paths_share_identity() {
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetShortPathNameW(input: *const u16, output: *mut u16, size: u32) -> u32;
        }

        let dir = std::env::temp_dir().join(format!("avocet path identity {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("module.avo");
        let source =
            "pub fn target() -> i64 { return 1 }\n\npub fn caller() -> i64 { return target() }\n";
        std::fs::write(&file, source).unwrap();
        let wide: Vec<u16> = file.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut short = vec![0u16; 32768];
        // SAFETY: both buffers are valid UTF-16 buffers and output has ample capacity.
        let size =
            unsafe { GetShortPathNameW(wide.as_ptr(), short.as_mut_ptr(), short.len() as u32) };
        if size > 0 && size < short.len() as u32 {
            let short_path = PathBuf::from(String::from_utf16_lossy(&short[..size as usize]));
            assert_ne!(
                short_path.to_string_lossy().to_lowercase(),
                file.to_string_lossy().to_lowercase(),
                "the Windows test volume must expose an 8.3 short path"
            );
            assert_eq!(path_to_key(&short_path), path_to_key(&file));
            assert_eq!(path_to_uri(&short_path), path_to_uri(&file));

            let raw_short_uri = format!(
                "file:///{}",
                encode_uri_path(&short_path.to_string_lossy().replace('\\', "/"))
            );
            let mut server = crate::LspServer::new();
            let opened = server.handle_message(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": { "textDocument": {
                    "uri": raw_short_uri,
                    "languageId": "avocet",
                    "version": 1,
                    "text": source
                } }
            }));
            assert!(
                opened[0]["params"]["diagnostics"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            let definition = server.handle_message(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "textDocument/definition",
                "params": {
                    "textDocument": { "uri": path_to_uri(&file) },
                    "position": { "line": 2, "character": 34 }
                }
            }));
            assert_eq!(definition[0]["result"]["uri"], path_to_uri(&file));
            assert_eq!(definition[0]["result"]["range"]["start"]["line"], 0);
        }
        let extended = PathBuf::from(format!(r"\\?\{}", file.display()));
        assert_eq!(path_to_key(&extended), path_to_key(&file));
        let uri = path_to_uri(&extended);
        assert_eq!(uri, path_to_uri(&file));
        assert_eq!(uri_to_path_buf(&uri), normalized_fs_path(&file));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_real_path_share_identity() {
        let root = std::env::temp_dir().join(format!("avocet symlink {}", std::process::id()));
        let real = root.join("real");
        let alias = root.join("alias");
        std::fs::create_dir_all(&real).unwrap();
        let file = real.join("module.avo");
        std::fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert_eq!(path_to_key(&alias.join("module.avo")), path_to_key(&file));
        assert_eq!(
            path_to_key(&alias.join("unsaved.avo")),
            path_to_key(&real.join("unsaved.avo"))
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
