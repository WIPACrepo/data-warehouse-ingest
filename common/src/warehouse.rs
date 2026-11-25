//! Warehouse path rules shared by Barbican and Citadel (REVIEW.md rev. 2,
//! B12).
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
/// another inbox's data (REVIEW.md rev. 2, B16). Must match
/// `citadel::storage::transfer::RESERVED_INFIX`.
pub const RESERVED_INFIX: &str = ".citadel-";

/// The path relative to the warehouse root, e.g. `"/exp/run1/"` →
/// `exp/run1`.
///
/// Errors (as a user-facing message) when the path is empty, contains a NUL
/// byte, or has any segment other than a plain name (`..`, `.`).
pub fn relative_warehouse_path(raw: &str) -> Result<PathBuf, String> {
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
        rel.push(segment);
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
