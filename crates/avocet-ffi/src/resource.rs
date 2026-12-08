//! RFC-0004 §4 C resource pairing rules backing `W6030 (missing_ffi_defer)`.
//!
//! A *creator* is a C function that hands ownership of a native resource to Avocet
//! (`*_open`, `*_create`, `*_new`, `*_alloc`, `malloc`, `fopen`, ...). Every creator call must
//! be paired with a matching *releaser* registered through `defer ffi { ... }` so the resource
//! is freed on normal return, `?` propagation, and task cancellation alike.

/// Classification of a foreign function name with respect to native resource ownership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceRole {
    /// Acquires a resource; `suggested_release` is the canonical releaser name.
    Creator { suggested_release: String },
    /// Releases a resource previously acquired by a creator.
    Releaser,
}

const CREATOR_VERBS: &[(&str, &str)] = &[
    ("open", "close"),
    ("create", "destroy"),
    ("new", "free"),
    ("alloc", "free"),
];

const RELEASE_VERBS: &[&str] = &[
    "close", "destroy", "free", "release", "delete", "finalize", "dispose", "unref",
];

/// libc creator → releaser pairs that do not follow the `prefix_verb` naming scheme.
const LIBC_PAIRS: &[(&str, &str)] = &[
    ("malloc", "free"),
    ("calloc", "free"),
    ("realloc", "free"),
    ("strdup", "free"),
    ("strndup", "free"),
    ("fopen", "fclose"),
    ("fdopen", "fclose"),
    ("tmpfile", "fclose"),
    ("opendir", "closedir"),
    ("popen", "pclose"),
    ("dlopen", "dlclose"),
];

fn libc_creator(name: &str) -> Option<&'static str> {
    LIBC_PAIRS.iter().find(|(c, _)| *c == name).map(|(_, r)| *r)
}

fn is_libc_releaser(name: &str) -> bool {
    LIBC_PAIRS.iter().any(|(_, r)| *r == name)
}

/// Splits `sqlite3_open_v2` into `("sqlite3", "open")` using the last creator/release verb
/// segment; returns `None` if no verb segment is present.
fn split_prefix_verb<'a>(name: &'a str, verbs: &[&str]) -> Option<(String, &'a str)> {
    let segments: Vec<&str> = name.split('_').collect();
    let idx = segments
        .iter()
        .rposition(|s| verbs.contains(&s.to_ascii_lowercase().as_str()))?;
    if idx == 0 {
        return None; // bare verb (`open`, `free`) is not prefixed API
    }
    Some((segments[..idx].join("_"), segments[idx]))
}

/// Classifies a C function by name as a resource creator or releaser.
pub fn classify_resource_fn(name: &str) -> Option<ResourceRole> {
    if let Some(release) = libc_creator(name) {
        return Some(ResourceRole::Creator {
            suggested_release: release.to_string(),
        });
    }
    if is_libc_releaser(name) {
        return Some(ResourceRole::Releaser);
    }
    let creator_verbs: Vec<&str> = CREATOR_VERBS.iter().map(|(c, _)| *c).collect();
    if let Some((prefix, verb)) = split_prefix_verb(name, &creator_verbs) {
        let release_verb = CREATOR_VERBS
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case(verb))
            .map_or("close", |(_, r)| *r);
        return Some(ResourceRole::Creator {
            suggested_release: format!("{prefix}_{release_verb}"),
        });
    }
    if split_prefix_verb(name, RELEASE_VERBS).is_some() {
        return Some(ResourceRole::Releaser);
    }
    None
}

/// Returns `true` if `releaser` releases resources produced by `creator`
/// (`sqlite3_open` ↔ `sqlite3_close_v2`, `malloc` ↔ `free`, `png_create` ↔ `png_destroy`).
pub fn is_matching_release(creator: &str, releaser: &str) -> bool {
    if let Some(expected) = libc_creator(creator) {
        return releaser == expected;
    }
    let creator_verbs: Vec<&str> = CREATOR_VERBS.iter().map(|(c, _)| *c).collect();
    let Some((c_prefix, _)) = split_prefix_verb(creator, &creator_verbs) else {
        return false;
    };
    match split_prefix_verb(releaser, RELEASE_VERBS) {
        Some((r_prefix, _)) => r_prefix == c_prefix,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_creators_and_releasers() {
        assert_eq!(
            classify_resource_fn("sqlite3_open"),
            Some(ResourceRole::Creator {
                suggested_release: "sqlite3_close".to_string()
            })
        );
        assert_eq!(
            classify_resource_fn("sqlite3_open_v2"),
            Some(ResourceRole::Creator {
                suggested_release: "sqlite3_close".to_string()
            })
        );
        assert_eq!(
            classify_resource_fn("png_create_read_struct"),
            Some(ResourceRole::Creator {
                suggested_release: "png_destroy".to_string()
            })
        );
        assert_eq!(
            classify_resource_fn("malloc"),
            Some(ResourceRole::Creator {
                suggested_release: "free".to_string()
            })
        );
        assert_eq!(classify_resource_fn("free"), Some(ResourceRole::Releaser));
        assert_eq!(
            classify_resource_fn("sqlite3_close_v2"),
            Some(ResourceRole::Releaser)
        );
        assert_eq!(classify_resource_fn("sqlite3_libversion"), None);
        assert_eq!(classify_resource_fn("open"), None);
    }

    #[test]
    fn matches_release_pairs() {
        assert!(is_matching_release("sqlite3_open", "sqlite3_close"));
        assert!(is_matching_release("sqlite3_open", "sqlite3_close_v2"));
        assert!(is_matching_release("malloc", "free"));
        assert!(is_matching_release("fopen", "fclose"));
        assert!(is_matching_release("zip_new", "zip_free"));
        assert!(!is_matching_release("sqlite3_open", "free"));
        assert!(!is_matching_release("malloc", "fclose"));
        assert!(!is_matching_release("sqlite3_open", "other_close"));
    }
}
