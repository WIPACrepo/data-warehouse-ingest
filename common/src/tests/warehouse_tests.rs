//! `warehouse_path` rules (REVIEW.md rev. 2, B12).

use crate::warehouse::{canonical_warehouse_path, relative_warehouse_path};
use std::path::PathBuf;

#[test]
fn test_relative_strips_root_and_slashes() {
    for raw in ["/exp/run1", "exp/run1", "/exp//run1/", "exp/run1/"] {
        assert_eq!(
            relative_warehouse_path(raw).unwrap(),
            PathBuf::from("exp/run1"),
            "{raw}"
        );
    }
}

#[test]
fn test_canonical_form_is_unique_per_directory() {
    for raw in ["/exp/run1", "exp/run1", "/exp//run1/"] {
        assert_eq!(canonical_warehouse_path(raw).unwrap(), "/exp/run1", "{raw}");
    }
}

/// `..` would let a path leave the warehouse; `.` gives a second spelling of
/// the same directory. Both are rejected, as are empty and root-only paths.
#[test]
fn test_rejects_escapes_and_empty() {
    for raw in [
        "",
        "/",
        "//",
        "../etc",
        "/exp/../../etc",
        "/exp/./run1",
        "./exp",
        "a\0b",
    ] {
        assert!(
            relative_warehouse_path(raw).is_err(),
            "{raw:?} must be rejected"
        );
        assert!(
            canonical_warehouse_path(raw).is_err(),
            "{raw:?} must be rejected"
        );
    }
}

#[test]
fn test_dots_inside_names_are_fine() {
    assert_eq!(
        canonical_warehouse_path("/exp/run.1/..data").unwrap(),
        "/exp/run.1/..data"
    );
}

/// B16: `.citadel-` is reserved for Citadel's temp dirs and commit markers.
#[test]
fn test_rejects_reserved_infix() {
    for raw in ["/exp/run1.citadel-commit", "/a.citadel-transfer-1-2/b"] {
        let err = relative_warehouse_path(raw).unwrap_err();
        assert!(err.contains(".citadel-"), "{raw}: {err}");
    }
    assert!(relative_warehouse_path("/exp/citadel-run").is_ok());
}
