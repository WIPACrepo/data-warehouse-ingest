//! `warehouse_path` rules.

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

/// `.citadel-` is reserved for Citadel's temp dirs and commit markers.
#[test]
fn test_rejects_reserved_infix() {
    for raw in ["/exp/run1.citadel-commit", "/a.citadel-transfer-1-2/b"] {
        let err = relative_warehouse_path(raw).unwrap_err();
        assert!(err.contains(".citadel-"), "{raw}: {err}");
    }
    assert!(relative_warehouse_path("/exp/citadel-run").is_ok());
}

/// NFC and NFD spellings are one path; long, control-character and
/// space-padded segments are refused.
#[test]
fn test_segment_rules() {
    let nfd = "/data/caf\u{65}\u{301}"; // e + combining acute
    let nfc = "/data/caf\u{e9}";
    assert_eq!(canonical_warehouse_path(nfd).unwrap(), nfc);
    assert_eq!(canonical_warehouse_path(nfc).unwrap(), nfc);
    assert!(canonical_warehouse_path("/Messdaten/Überlauf").is_ok());

    let long = "x".repeat(256);
    for bad in [
        format!("/a/{long}"),
        "/a/line\nbreak".to_string(),
        "/a/tab\there".to_string(),
        "/a/ padded".to_string(),
        "/a/padded ".to_string(),
        format!("/{}", vec!["y".repeat(200); 25].join("/")),
    ] {
        assert!(canonical_warehouse_path(&bad).is_err(), "{bad:?}");
    }
    assert!(canonical_warehouse_path(&format!("/a/{}", "x".repeat(255))).is_ok());
    assert!(canonical_warehouse_path("/a/inner space").is_ok());
}

#[test]
fn test_destination_names() {
    use crate::warehouse::check_destination_name;
    for ok in ["warehouse", "sim", "raw-2027", "a"] {
        assert!(check_destination_name(ok).is_ok(), "{ok}");
    }
    let long = "a".repeat(64);
    for bad in ["", "Sim", "a_b", "a/b", "a.b", long.as_str()] {
        assert!(check_destination_name(bad).is_err(), "{bad}");
    }
}

mod nesting {
    use crate::warehouse::{ancestor_paths, conflict_filter, conflict_message, descendant_regex};

    #[test]
    fn ancestors_outermost_first() {
        assert_eq!(ancestor_paths("/a/b/c"), vec!["/a", "/a/b"]);
        assert!(ancestor_paths("/a").is_empty());
    }

    /// Names are matched literally: regex metacharacters are escaped, and
    /// only paths strictly below match (not `/a/bc` for `/a/b`).
    #[test]
    fn descendant_regex_is_literal_and_strict() {
        assert_eq!(descendant_regex("/a.b"), r"^\/a\.b/");
        let pattern = descendant_regex("/a.b(1)");
        let re = regex_lite(&pattern);
        assert!(re("/a.b(1)/x"));
        assert!(!re("/aXb(1)/x"));
        assert!(!re("/a.b(1)"));
        assert!(!re("/a.b(1)x/y"));
    }

    /// Minimal matcher for the escaped, anchored prefix regexes produced
    /// above (`^` + escaped literal): unescape and compare prefixes.
    fn regex_lite(re: &str) -> impl Fn(&str) -> bool + use<> {
        let mut literal = String::new();
        let mut chars = re.trim_start_matches('^').chars();
        while let Some(c) = chars.next() {
            literal.push(if c == '\\' { chars.next().unwrap() } else { c });
        }
        move |s: &str| s.starts_with(&literal)
    }

    #[test]
    fn filter_has_the_three_rules() {
        let f = conflict_filter("warehouse", "/a/b");
        assert_eq!(f.get_str("destination"), Ok("warehouse"));
        let or = f.get_array("$or").unwrap();
        assert_eq!(or.len(), 3);
        assert_eq!(
            or[0].as_document().unwrap().get_str("warehouse_path"),
            Ok("/a/b")
        );
    }

    #[test]
    fn messages_name_only_ancestors() {
        let mut other = crate::test_utils::create_test_inbox("x", 0);
        other.warehouse_path = "/a/b".into();
        assert!(conflict_message("/a/b", &other).contains("already exists"));
        other.warehouse_path = "/a".into();
        assert!(conflict_message("/a/b", &other).contains("inside '/a'"));
        other.warehouse_path = "/a/b/secret".into();
        let msg = conflict_message("/a/b", &other);
        assert!(!msg.contains("secret"), "{msg}");
    }
}
