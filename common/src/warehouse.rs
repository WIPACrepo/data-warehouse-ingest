//! Warehouse path rules shared by Barbican and Citadel.
//!
//! An inbox's `warehouse_path` names where its data is published, **inside**
//! the warehouse: the files land at `{CITADEL_PROTECTED_BASE_PATH}/{path}`,
//! with any leading `/` ignored. Catalog and LTA are told the same
//! `warehouse_path`.
//!
//! Only plain path segments are allowed, and no segment may contain
//! [`RESERVED_INFIX`]. `..` and `.` are rejected so a path
//! cannot leave the warehouse or name the same directory two ways, and so
//! the unique index on `warehouse_path` sees one spelling per directory
//! (Barbican stores [`canonical_warehouse_path`]).

use std::path::PathBuf;

/// Reserved in warehouse path segments: Citadel names its temporary
/// transfer directories and commit markers `{leaf}.citadel-*` next to a
/// destination, so a rerun can recognise and clean them up without touching
/// another inbox's data. Must match
/// `citadel::storage::transfer::RESERVED_INFIX`.
pub const RESERVED_INFIX: &str = ".citadel-";

/// The path relative to the warehouse root, e.g. `"/exp/run1/"` →
/// `exp/run1`.
///
/// Check a destination name: 1–63 characters of `a-z`, `0-9` and `-`
/// (usable in Kubernetes object names and config keys). User-facing
/// message on error.
pub fn check_destination_name(name: &str) -> Result<(), String> {
    let ok = (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "destination '{name}' must be 1-63 characters of a-z, 0-9 and '-'"
        ))
    }
}

/// Most bytes in one path segment (`NAME_MAX`) and in the whole path.
pub const MAX_SEGMENT_BYTES: usize = 255;
pub const MAX_PATH_BYTES: usize = 4096;

/// Errors (as a user-facing message) when the path is empty, contains a NUL
/// byte, or has any segment other than a plain name (`..`, `.`).
///
/// Segments are Unicode-normalised to NFC, so the NFC and NFD spellings of
/// a name (`é` as one or two code points) are one path. After that a segment
/// must be at most [`MAX_SEGMENT_BYTES`], contain no control character, and
/// not start or end with whitespace (look-alike paths); the whole path at
/// most [`MAX_PATH_BYTES`].
pub fn relative_warehouse_path(raw: &str) -> Result<PathBuf, String> {
    use unicode_normalization::UnicodeNormalization;
    if raw.contains('\0') {
        return Err("warehouse_path must not contain a NUL byte".to_string());
    }
    // Split on `/` ourselves: `Path::components` silently drops interior `.`
    // segments, which would hide a second spelling of the same directory.
    let mut rel = PathBuf::new();
    for segment in raw.split('/').filter(|s| !s.is_empty()) {
        if segment == "." || segment == ".." {
            return Err(format!(
                "warehouse_path '{raw}' may only contain plain path segments \
                 ('.' and '..' are not allowed)"
            ));
        }
        if segment.contains(RESERVED_INFIX) {
            return Err(format!(
                "warehouse_path '{raw}' may not contain '{RESERVED_INFIX}' \
                 (reserved for Citadel's transfer bookkeeping)"
            ));
        }
        let segment: String = segment.nfc().collect();
        if segment.len() > MAX_SEGMENT_BYTES {
            return Err(format!(
                "warehouse_path segments may be at most {MAX_SEGMENT_BYTES} bytes"
            ));
        }
        if segment.chars().any(char::is_control) {
            return Err("warehouse_path must not contain control characters".to_string());
        }
        if segment.starts_with(char::is_whitespace) || segment.ends_with(char::is_whitespace) {
            return Err(format!(
                "warehouse_path segment '{segment}' must not start or end with whitespace"
            ));
        }
        rel.push(segment);
    }
    if rel.as_os_str().len() > MAX_PATH_BYTES {
        return Err(format!(
            "warehouse_path may be at most {MAX_PATH_BYTES} bytes"
        ));
    }
    if rel.as_os_str().is_empty() {
        return Err("warehouse_path must name a directory inside the warehouse".to_string());
    }
    Ok(rel)
}

/// The single stored spelling of a warehouse path: a leading `/`, no
/// trailing `/`, no repeated `/` (e.g. `"exp//run1/"` → `"/exp/run1"`).
pub fn canonical_warehouse_path(raw: &str) -> Result<String, String> {
    let rel = relative_warehouse_path(raw)?;
    Ok(format!("/{}", rel.to_string_lossy()))
}

// ---------------------------------------------------------------------------
// Nesting rules between inboxes
// ---------------------------------------------------------------------------
//
// Policy (first come, first served; no namespaces):
//
// | Other inbox's path is ... | other inbox open | published | deleted |
// |---------------------------|------------------|-----------|---------|
// | the same path             | refused          | refused   | refused (paths are never reused) |
// | an ancestor of the new one| refused          | allowed (the new data lands inside that dataset) | allowed |
// | a descendant of the new one| refused         | refused (the new publish could never commit: its destination already has content) | allowed |
//
// "Open" is every status except `published` and `deleted` (a `failed` inbox
// still holds its path until it is deleted).

use crate::models::{InboxDB, InboxStatus};
use mongodb::bson::{Bson, Document, doc};

/// The canonical paths of every ancestor of the canonical path `path`,
/// outermost first: `"/a/b/c"` → `["/a", "/a/b"]`.
pub fn ancestor_paths(path: &str) -> Vec<String> {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    (1..segments.len())
        .map(|n| format!("/{}", segments[..n].join("/")))
        .collect()
}

/// An anchored regular expression matching the canonical paths strictly
/// below the canonical path `path`: `"/a.b"` → `"^/a\.b/"`. Every ASCII
/// character other than a letter or digit is escaped, so names are matched
/// literally.
pub fn descendant_regex(path: &str) -> String {
    let mut re = String::from("^");
    for c in path.chars() {
        if c.is_ascii() && !c.is_ascii_alphanumeric() {
            re.push('\\');
        }
        re.push(c);
    }
    re.push('/');
    re
}

fn status(s: InboxStatus) -> Bson {
    mongodb::bson::to_bson(&s).expect("InboxStatus serializes")
}

/// One MongoDB filter matching every inbox **of `destination`** that blocks
/// a new inbox at the canonical `path` (table above); other destinations
/// never conflict. Uses the `{destination, warehouse_path}` index.
pub fn conflict_filter(destination: &str, path: &str) -> Document {
    let open = doc! { "$nin": [status(InboxStatus::Published), status(InboxStatus::Deleted)] };
    doc! {
        "destination": destination,
        "$or": [
            { "warehouse_path": path },
            { "warehouse_path": { "$in": ancestor_paths(path) }, "status": open },
            {
                "warehouse_path": { "$regex": descendant_regex(path) },
                "status": { "$ne": status(InboxStatus::Deleted) },
            },
        ]
    }
}

/// Why `existing` (found by [`conflict_filter`]) blocks a new inbox at
/// `path`, as a user-facing message. Another user's path is only named
/// when it is an ancestor, which the caller's own path already reveals.
pub fn conflict_message(path: &str, existing: &InboxDB) -> String {
    if existing.warehouse_path == path {
        "An inbox already exists for this warehouse path".to_string()
    } else if path.starts_with(&format!("{}/", existing.warehouse_path)) {
        format!(
            "warehouse_path '{path}' is inside '{}', which belongs to an inbox that is \
             not published yet",
            existing.warehouse_path
        )
    } else {
        format!(
            "warehouse_path '{path}' contains the path of another inbox that is still \
             open or already published"
        )
    }
}
