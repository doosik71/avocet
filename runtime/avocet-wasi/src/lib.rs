//! Filesystem, clock and stdin for the Wasm guest, using Rust's WASI Preview 2 runtime.

use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "../../avocet-rt/src/stdin.rs"]
mod stdin;

wit_bindgen::generate!({ world: "system-runtime" });

struct Runtime;

export!(Runtime);

impl exports::avocet::system::runtime::Guest for Runtime {
    fn call(op: u32, first: String, second: String, number: i64) -> Vec<u8> {
        dispatch(op, &first, &second, number)
    }
}

// The first word is the numeric value or the result tag. A string follows its length word.
// A list starts with its count and stores a length word followed by the bytes for each item.
fn word(value: i64) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

fn string(text: &str) -> Vec<u8> {
    let mut data = word(text.len() as i64);
    data.extend(text.as_bytes());
    data
}

fn strings(items: &[String]) -> Vec<u8> {
    let mut data = word(items.len() as i64);
    for item in items {
        data.extend(string(item));
    }
    data
}

fn optional(text: Option<String>) -> Vec<u8> {
    match text {
        None => word(0),
        Some(text) => {
            let mut data = word(1);
            data.extend(string(&text));
            data
        }
    }
}

fn result<T>(path: &str, value: io::Result<T>, encode: impl FnOnce(T) -> Vec<u8>) -> Vec<u8> {
    match value {
        Ok(value) => {
            let mut data = word(0);
            data.extend(encode(value));
            data
        }
        Err(error) => {
            let kind = match error.kind() {
                io::ErrorKind::PermissionDenied => "PermissionDenied",
                io::ErrorKind::NotFound => "NotFound",
                io::ErrorKind::AlreadyExists => "AlreadyExists",
                io::ErrorKind::InvalidInput => "InvalidInput",
                io::ErrorKind::InvalidData => "InvalidData",
                io::ErrorKind::Interrupted => "Interrupted",
                io::ErrorKind::NotADirectory => "NotADirectory",
                io::ErrorKind::IsADirectory => "IsADirectory",
                io::ErrorKind::DirectoryNotEmpty => "DirectoryNotEmpty",
                io::ErrorKind::Unsupported => "Unsupported",
                _ => "Other",
            };
            let mut data = word(1);
            data.extend(string(&format!("{kind}: {path}: {error}")));
            data
        }
    }
}

fn unix_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn normalize(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut components = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if components.last().is_some_and(|c| *c != "..") => {
                components.pop();
            }
            ".." if absolute => {}
            _ => components.push(part),
        }
    }
    if absolute {
        format!("/{}", components.join("/"))
    } else if components.is_empty() {
        ".".into()
    } else {
        components.join("/")
    }
}

fn rename_new(from: &str, to: &str) -> io::Result<()> {
    if fs::metadata(from)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "rename_new moves files only on WASI",
        ));
    }
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

fn dispatch(op: u32, first: &str, second: &str, number: i64) -> Vec<u8> {
    let path = Path::new(first);
    let name = |part: Option<&std::ffi::OsStr>| part.map(|p| p.to_string_lossy().into_owned());
    let unit = |()| word(0);
    match op {
        0 => result(first, fs::read_to_string(path), |s| string(&s)),
        1 => result(first, fs::write(path, second), unit),
        2 => result(
            first,
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| f.write_all(second.as_bytes())),
            unit,
        ),
        3 => word(i64::from(path.exists())),
        4 => word(i64::from(path.is_file())),
        5 => word(i64::from(path.is_dir())),
        6 => result(first, fs::create_dir_all(path), unit),
        7 => {
            let entries = fs::read_dir(path).and_then(|dir| {
                let mut entries = dir
                    .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                    .collect::<io::Result<Vec<_>>>()?;
                entries.sort();
                Ok(entries)
            });
            result(first, entries, |s| strings(&s))
        }
        8 => result(first, fs::metadata(path), |m| word(m.len() as i64)),
        9 => result(first, fs::metadata(path).and_then(|m| m.modified()), |t| {
            word(unix_ms(t))
        }),
        10 => result(first, fs::copy(path, second), |n| word(n as i64)),
        11 => result(first, fs::rename(path, second), unit),
        12 => result(first, fs::remove_file(path), unit),
        13 => result(first, fs::remove_dir(path), unit),
        14 => result(first, fs::remove_dir_all(path), unit),
        15 => string("/tmp"),
        16 => result(".", std::env::current_dir(), |dir| {
            string(&dir.to_string_lossy())
        }),
        17 => result(first, fs::read_to_string(path), |s| {
            strings(&s.lines().map(str::to_owned).collect::<Vec<_>>())
        }),
        18 => result(
            first,
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .and_then(|mut f| f.write_all(second.as_bytes())),
            unit,
        ),
        19 => result(second, rename_new(first, second), unit),
        20 => string(&path.join(second).to_string_lossy()),
        21 => string(&normalize(first)),
        22 => word(i64::from(path.is_absolute())),
        23 => optional(path.parent().map(|p| {
            if p.as_os_str().is_empty() {
                ".".into()
            } else {
                p.to_string_lossy().into_owned()
            }
        })),
        24 => optional(name(path.file_name())),
        25 => optional(name(path.file_stem())),
        26 => optional(name(path.extension()).filter(|s| !s.is_empty())),
        27 => {
            let mut path = PathBuf::from(path);
            path.set_extension(second.trim_start_matches('.'));
            string(&path.to_string_lossy())
        }
        28 => strings(
            &Path::new(&normalize(first))
                .components()
                .filter_map(|p| match p {
                    Component::CurDir => None,
                    p => Some(p.as_os_str().to_string_lossy().into_owned()),
                })
                .collect::<Vec<_>>(),
        ),
        29 => string(first),
        30 => string("/"),
        31 => {
            static START: OnceLock<Instant> = OnceLock::new();
            word(
                i64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos())
                    .unwrap_or(i64::MAX),
            )
        }
        32 => word(unix_ms(SystemTime::now())),
        33 => {
            if number > 0 {
                std::thread::sleep(Duration::from_nanos(number as u64));
            }
            word(0)
        }
        34 => {
            let mut text =
                format!("{:?}", Duration::from_nanos(number.unsigned_abs())).replace('µ', "u");
            if number < 0 {
                text.insert(0, '-');
            }
            string(&text)
        }
        35 => word(i64::from(first.starts_with(second))),
        36 => word(i64::from(first.contains(second))),
        37 => result("stdin", stdin::read_line(io::stdin().lock()), optional),
        _ => unreachable!("invalid WASI operation {op}"),
    }
}
