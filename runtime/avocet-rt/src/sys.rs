//! `std.fs`, `std.path` and `std.time` runtime (Week 50).
//!
//! Every entry point is listed in [`crate::core::CORE_FNS`], so the Cranelift JIT and AOT
//! backends reach it the same way as the Week 49 string and list functions.
//!
//! - **Results**: fallible functions return a ready `Result<T, str>` box (`Ok` = tag 0,
//!   `Err` = tag 1). Error text is `"<Kind>: <path>: <os message>"`, where `<Kind>` is one of
//!   [`error_kind`]'s stable names, so programs can test `e.starts_with("NotFound")` on every
//!   platform.
//! - **Paths** use `/` everywhere; on Windows `\` is accepted as a separator too and drive
//!   prefixes (`C:/`) are absolute. `std.path` is purely lexical.
//! - **Time**: `Instant` is nanoseconds on a monotonic clock since the first clock read in the
//!   process, and `Duration` is signed nanoseconds; both are plain `i64`s.

use std::fs;
use std::io::{self, Write};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::collections::{avocet_str_bytes, avocet_tagged_new1};

const TAG_OK: i64 = 0;
const TAG_ERR: i64 = 1;
const TAG_SOME: i64 = 1;

/// # Safety
/// `s` must be null or a valid Avocet string.
unsafe fn arg<'a>(s: *const u8) -> &'a str {
    std::str::from_utf8(unsafe { avocet_str_bytes(s) }).unwrap_or("")
}

fn new_str(s: &str) -> i64 {
    // SAFETY: `s` is a valid UTF-8 buffer of `s.len()` bytes.
    unsafe { crate::collections::avocet_str_new(s.as_ptr(), s.len()) as i64 }
}

fn new_str_list(items: &[String]) -> i64 {
    let ptrs: Vec<i64> = items.iter().map(|s| new_str(s)).collect();
    crate::core::new_list(&ptrs) as i64
}

fn ok(payload: i64) -> *mut u8 {
    avocet_tagged_new1(TAG_OK, payload)
}

fn some_str(s: &str) -> *mut u8 {
    avocet_tagged_new1(TAG_SOME, new_str(s))
}

/// Stable, platform-independent name for an I/O error.
pub fn error_kind(e: &io::Error) -> &'static str {
    use io::ErrorKind as K;
    match e.kind() {
        K::NotFound => "NotFound",
        K::PermissionDenied => "PermissionDenied",
        K::AlreadyExists => "AlreadyExists",
        K::InvalidInput => "InvalidInput",
        K::InvalidData => "InvalidData",
        K::NotADirectory => "NotADirectory",
        K::IsADirectory => "IsADirectory",
        K::DirectoryNotEmpty => "DirectoryNotEmpty",
        K::Unsupported => "Unsupported",
        _ => "Other",
    }
}

fn err(path: &str, e: &io::Error) -> *mut u8 {
    let msg = format!("{}: {path}: {e}", error_kind(e));
    avocet_tagged_new1(TAG_ERR, new_str(&msg))
}

fn result<T>(path: &str, r: io::Result<T>, payload: impl FnOnce(T) -> i64) -> *mut u8 {
    match r {
        Ok(v) => ok(payload(v)),
        Err(e) => err(path, &e),
    }
}

// ---------------------------------------------------------------------------------------------
// std.path (lexical)
// ---------------------------------------------------------------------------------------------

fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// `p` with `/` separators.
pub fn to_slash(p: &str) -> String {
    if cfg!(windows) {
        p.replace('\\', "/")
    } else {
        p.to_string()
    }
}

/// Root prefix of a `/`-separated path: `//` (UNC), `/`, `C:/`, `C:` or empty.
fn root_prefix(p: &str) -> &str {
    let b = p.as_bytes();
    if cfg!(windows) && b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return if b.get(2) == Some(&b'/') {
            &p[..3]
        } else {
            &p[..2]
        };
    }
    if cfg!(windows) && p.starts_with("//") {
        return "//";
    }
    if p.starts_with('/') { "/" } else { "" }
}

pub fn path_is_absolute(p: &str) -> bool {
    let p = to_slash(p);
    let root = root_prefix(&p);
    root.ends_with('/')
}

/// Lexical normalization: `/` separators, no `.`, `..` folded where possible, no doubled or
/// trailing separators. An empty result is `.`.
pub fn path_normalize(p: &str) -> String {
    let p = to_slash(p);
    let root = root_prefix(&p).to_string();
    let rooted = root.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in p[root.len()..].split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                _ if rooted => {}
                _ => parts.push(".."),
            },
            other => parts.push(other),
        }
    }
    let body = parts.join("/");
    match (root.is_empty(), body.is_empty()) {
        (true, true) => ".".into(),
        (_, true) => root,
        _ => root + &body,
    }
}

pub fn path_join(a: &str, b: &str) -> String {
    if a.is_empty() || path_is_absolute(b) {
        return b.to_string();
    }
    if b.is_empty() {
        return a.to_string();
    }
    let a = a.trim_end_matches(is_sep);
    if a.is_empty() {
        // `a` was only separators: the root.
        return format!("/{b}");
    }
    format!("{a}/{b}")
}

/// The last component, unless the path ends in `..`, is a root, or is empty.
pub fn path_file_name(p: &str) -> Option<String> {
    let p = to_slash(p);
    let root_len = root_prefix(&p).len();
    let trimmed = p[root_len..].trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or("");
    match name {
        "" | "." | ".." => None,
        n => Some(n.to_string()),
    }
}

pub fn path_parent(p: &str) -> Option<String> {
    let p = to_slash(p);
    let root = root_prefix(&p);
    let rest = p[root.len()..].trim_end_matches('/');
    if rest.is_empty() {
        return None;
    }
    match rest.rfind('/') {
        Some(i) => {
            let parent = rest[..i].trim_end_matches('/');
            Some(format!("{root}{parent}"))
        }
        None if root.is_empty() => Some(".".into()),
        None => Some(root.to_string()),
    }
}

fn split_ext(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(0) | None => (name, None),
        Some(i) => (&name[..i], Some(&name[i + 1..])),
    }
}

pub fn path_stem(p: &str) -> Option<String> {
    path_file_name(p).map(|n| split_ext(&n).0.to_string())
}

pub fn path_extension(p: &str) -> Option<String> {
    let name = path_file_name(p)?;
    match split_ext(&name).1 {
        Some("") | None => None,
        Some(e) => Some(e.to_string()),
    }
}

pub fn path_with_extension(p: &str, ext: &str) -> String {
    let Some(name) = path_file_name(p) else {
        return p.to_string();
    };
    let p = to_slash(p);
    let trimmed = p.trim_end_matches('/');
    let dir = &trimmed[..trimmed.len() - name.len()];
    let stem = split_ext(&name).0;
    let ext = ext.trim_start_matches('.');
    if ext.is_empty() {
        format!("{dir}{stem}")
    } else {
        format!("{dir}{stem}.{ext}")
    }
}

/// Components of the normalized path; an absolute path starts with its root (`/`, `C:/`).
pub fn path_components(p: &str) -> Vec<String> {
    let n = path_normalize(p);
    let root = root_prefix(&n).to_string();
    let mut out = Vec::new();
    if !root.is_empty() {
        out.push(root.clone());
    }
    out.extend(
        n[root.len()..]
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .map(String::from),
    );
    out
}

pub fn path_to_native(p: &str) -> String {
    if cfg!(windows) {
        p.replace('/', "\\")
    } else {
        p.to_string()
    }
}

macro_rules! str_fn {
    ($(#[$m:meta])* $name:ident($($a:ident),*) => $body:expr) => {
        $(#[$m])*
        ///
        /// # Safety
        /// All arguments must be null or valid Avocet strings.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($a: *const u8),*) -> i64 {
            $(let $a = unsafe { arg($a) };)*
            $body
        }
    };
}

str_fn!(
    /// `path.join(a, b)`.
    avocet_path_join(a, b) => new_str(&path_join(a, b))
);
str_fn!(
    /// `path.normalize(p)`.
    avocet_path_normalize(p) => new_str(&path_normalize(p))
);
str_fn!(
    /// `path.is_absolute(p)`.
    avocet_path_is_absolute(p) => i64::from(path_is_absolute(p))
);
str_fn!(
    /// `path.parent(p)`: `str?`.
    avocet_path_parent(p) => path_parent(p).map_or(0, |s| some_str(&s) as i64)
);
str_fn!(
    /// `path.file_name(p)`: `str?`.
    avocet_path_file_name(p) => path_file_name(p).map_or(0, |s| some_str(&s) as i64)
);
str_fn!(
    /// `path.stem(p)`: `str?`.
    avocet_path_stem(p) => path_stem(p).map_or(0, |s| some_str(&s) as i64)
);
str_fn!(
    /// `path.extension(p)`: `str?`.
    avocet_path_extension(p) => path_extension(p).map_or(0, |s| some_str(&s) as i64)
);
str_fn!(
    /// `path.with_extension(p, ext)`.
    avocet_path_with_extension(p, ext) => new_str(&path_with_extension(p, ext))
);
str_fn!(
    /// `path.components(p)`: `[str]`.
    avocet_path_components(p) => new_str_list(&path_components(p))
);
str_fn!(
    /// `path.to_native(p)`.
    avocet_path_to_native(p) => new_str(&path_to_native(p))
);

/// `path.separator()`: the platform's native separator.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_path_separator() -> i64 {
    new_str(std::path::MAIN_SEPARATOR_STR)
}

// ---------------------------------------------------------------------------------------------
// std.fs (synchronous)
// ---------------------------------------------------------------------------------------------

str_fn!(
    /// `fs.read_text(p)`: `Result<str, str>`; invalid UTF-8 is `InvalidData`.
    avocet_fs_read_text(p) => result(p, fs::read_to_string(p), |s| new_str(&s)) as i64
);
str_fn!(
    /// `fs.read_lines(p)`: `Result<[str], str>` without line terminators (`\n` or `\r\n`).
    avocet_fs_read_lines(p) => result(p, fs::read_to_string(p), |s| {
        let lines: Vec<String> = s.lines().map(String::from).collect();
        new_str_list(&lines)
    }) as i64
);
str_fn!(
    /// `fs.write_text(p, text)`: creates or truncates `p`.
    avocet_fs_write_text(p, text) => result(p, fs::write(p, text), |()| 0) as i64
);
str_fn!(
    /// `fs.append_text(p, text)`: creates `p` if missing.
    avocet_fs_append_text(p, text) => {
        let r = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .and_then(|mut f| f.write_all(text.as_bytes()));
        result(p, r, |()| 0) as i64
    }
);
str_fn!(
    /// `fs.exists(p)`.
    avocet_fs_exists(p) => i64::from(std::path::Path::new(p).exists())
);
str_fn!(
    /// `fs.is_file(p)`.
    avocet_fs_is_file(p) => i64::from(std::path::Path::new(p).is_file())
);
str_fn!(
    /// `fs.is_dir(p)`.
    avocet_fs_is_dir(p) => i64::from(std::path::Path::new(p).is_dir())
);
str_fn!(
    /// `fs.create_dir(p)`: creates missing parents too; an existing directory is not an error.
    avocet_fs_create_dir(p) => result(p, fs::create_dir_all(p), |()| 0) as i64
);
str_fn!(
    /// `fs.list_dir(p)`: entry names, sorted.
    avocet_fs_list_dir(p) => {
        let r = fs::read_dir(p).and_then(|rd| {
            let mut names = rd
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect::<io::Result<Vec<String>>>()?;
            names.sort();
            Ok(names)
        });
        result(p, r, |names| new_str_list(&names)) as i64
    }
);
str_fn!(
    /// `fs.file_size(p)`: bytes.
    avocet_fs_file_size(p) => result(p, fs::metadata(p), |m| m.len() as i64) as i64
);
str_fn!(
    /// `fs.modified_ms(p)`: last modification, milliseconds since the Unix epoch.
    avocet_fs_modified_ms(p) => {
        let r = fs::metadata(p).and_then(|m| m.modified()).map(|t| {
            t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
        });
        result(p, r, |ms| ms) as i64
    }
);
str_fn!(
    /// `fs.copy(from, to)`: bytes copied.
    avocet_fs_copy(from, to) => result(from, fs::copy(from, to), |n| n as i64) as i64
);
str_fn!(
    /// `fs.rename(from, to)`.
    avocet_fs_rename(from, to) => result(from, fs::rename(from, to), |()| 0) as i64
);
str_fn!(
    /// `fs.remove_file(p)`.
    avocet_fs_remove_file(p) => result(p, fs::remove_file(p), |()| 0) as i64
);
str_fn!(
    /// `fs.remove_dir(p)`: the directory must be empty.
    avocet_fs_remove_dir(p) => result(p, fs::remove_dir(p), |()| 0) as i64
);
str_fn!(
    /// `fs.remove_dir_all(p)`: the directory and everything in it (symlinks are not followed).
    avocet_fs_remove_dir_all(p) => result(p, fs::remove_dir_all(p), |()| 0) as i64
);

fn display_dir(p: &std::path::Path) -> String {
    let s = to_slash(&p.to_string_lossy());
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.ends_with(':') {
        s
    } else {
        trimmed.to_string()
    }
}

/// `fs.temp_dir()`, with `/` separators and no trailing separator.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_fs_temp_dir() -> i64 {
    new_str(&display_dir(&std::env::temp_dir()))
}

/// `fs.current_dir()`: `Result<str, str>`.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_fs_current_dir() -> i64 {
    result(".", std::env::current_dir(), |d| new_str(&display_dir(&d))) as i64
}

// ---------------------------------------------------------------------------------------------
// std.time
// ---------------------------------------------------------------------------------------------

fn clock_base() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

/// `time.now()`: monotonic nanoseconds since the process's first clock read.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_time_now_ns() -> i64 {
    let base = clock_base();
    i64::try_from(base.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

/// `time.unix_ms()`: wall-clock milliseconds since the Unix epoch.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_time_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// `time.sleep(d)`: non-positive durations return immediately.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_time_sleep_ns(ns: i64) -> i64 {
    if ns > 0 {
        std::thread::sleep(Duration::from_nanos(ns as u64));
    }
    0
}

/// `d.to_str()` / `"{d}"`: `1.5s`, `250ms`, `12.5us`, `800ns`, `-2s`.
pub fn format_duration(ns: i64) -> String {
    let text = format!("{:?}", Duration::from_nanos(ns.unsigned_abs())).replace('µ', "u");
    if ns < 0 { format!("-{text}") } else { text }
}

/// Runtime entry for [`format_duration`].
#[unsafe(no_mangle)]
pub extern "C" fn avocet_duration_fmt(ns: i64) -> i64 {
    new_str(&format_duration(ns))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_paths() {
        assert_eq!(path_join("a/b", "c.txt"), "a/b/c.txt");
        assert_eq!(path_join("a/b/", "c"), "a/b/c");
        assert_eq!(path_join("a", "/etc"), "/etc");
        assert_eq!(path_join("", "c"), "c");
        assert_eq!(path_normalize("a/./b/../c//d/"), "a/c/d");
        assert_eq!(path_normalize("../x/../../y"), "../../y");
        assert_eq!(path_normalize("/../a"), "/a");
        assert_eq!(path_normalize("./"), ".");
        assert_eq!(path_parent("a/b/c.txt").as_deref(), Some("a/b"));
        assert_eq!(path_parent("c.txt").as_deref(), Some("."));
        assert_eq!(path_parent("/a").as_deref(), Some("/"));
        assert_eq!(path_parent("/"), None);
        assert_eq!(path_file_name("a/b/c.tar.gz/").as_deref(), Some("c.tar.gz"));
        assert_eq!(path_file_name("a/.."), None);
        assert_eq!(path_stem("a/c.tar.gz").as_deref(), Some("c.tar"));
        assert_eq!(path_stem("a/.bashrc").as_deref(), Some(".bashrc"));
        assert_eq!(path_extension("a/c.tar.gz").as_deref(), Some("gz"));
        assert_eq!(path_extension("a/.bashrc"), None);
        assert_eq!(path_extension("a/b."), None);
        assert_eq!(path_with_extension("a/b.txt", "md"), "a/b.md");
        assert_eq!(path_with_extension("a/b.txt", ""), "a/b");
        assert_eq!(path_with_extension("a/b", ".rs"), "a/b.rs");
        assert_eq!(path_components("/a/./b/../c"), ["/", "a", "c"]);
        assert!(path_is_absolute("/x"));
        assert!(!path_is_absolute("x/y"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths() {
        assert!(path_is_absolute("C:/x"));
        assert!(path_is_absolute("C:\\x"));
        assert!(!path_is_absolute("C:x"));
        assert_eq!(path_normalize("C:\\a\\..\\b"), "C:/b");
        assert_eq!(path_parent("C:/a").as_deref(), Some("C:/"));
        assert_eq!(path_components("C:\\a\\b"), ["C:/", "a", "b"]);
        assert_eq!(path_to_native("a/b"), "a\\b");
    }

    #[test]
    fn durations_format_like_rust() {
        assert_eq!(format_duration(1_500_000_000), "1.5s");
        assert_eq!(format_duration(250_000_000), "250ms");
        assert_eq!(format_duration(12_500), "12.5us");
        assert_eq!(format_duration(800), "800ns");
        assert_eq!(format_duration(-2_000_000_000), "-2s");
        assert_eq!(format_duration(0), "0ns");
    }

    #[test]
    fn io_errors_have_stable_kinds() {
        let e = fs::read_to_string("definitely/missing/avocet.txt").unwrap_err();
        assert_eq!(error_kind(&e), "NotFound");
    }
}
