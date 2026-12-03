//! External symlinks only into allowed roots (architecture decision 27).

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use super::test_utils::TestFixture;
use crate::config::{CitadelConfig, parse_external_roots};
use crate::storage::transfer::{AuditContext, ExternalPolicy, TransferError, transfer_files};

/// Publish `inbox` with `roots`, scan on or off; the error list on failure.
async fn publish(
    fixture: &TestFixture,
    inbox: &std::path::Path,
    roots: Vec<PathBuf>,
    scan: bool,
) -> Result<(), String> {
    let mut cfg = fixture.config.clone();
    cfg.inbox.external_symlink_roots = roots;
    cfg.inbox.pre_transfer_integrity_scan = scan;
    let dest = fixture.protected_base.join(inbox.file_name().unwrap());
    transfer_files(inbox, &dest, &cfg, 2, 1, AuditContext::new(None, None))
        .await
        .map(|_| ())
        .map_err(|e| match e {
            TransferError::TransferFailed { errors, .. } => format!("{errors:?}"),
            other => format!("{other:?}"),
        })
}

/// Into a root: published (scan on and off). Outside every root: refused.
#[tokio::test]
async fn only_targets_under_a_root_are_published() {
    let fixture = TestFixture::new();
    let shared = tempfile::tempdir().unwrap();
    fs::create_dir(shared.path().join("allowed")).unwrap();
    fs::write(shared.path().join("allowed/data"), "ok").unwrap();
    fs::write(shared.path().join("elsewhere"), "no").unwrap();
    let root = shared.path().join("allowed");

    for scan in [true, false] {
        let inbox = fixture.inbox_base.join(format!("in-{scan}"));
        fs::create_dir_all(&inbox).unwrap();
        symlink(root.join("data"), inbox.join("link")).unwrap();
        publish(&fixture, &inbox, vec![root.clone()], scan)
            .await
            .unwrap_or_else(|e| panic!("scan={scan}: {e}"));

        let inbox = fixture.inbox_base.join(format!("out-{scan}"));
        fs::create_dir_all(&inbox).unwrap();
        symlink(shared.path().join("elsewhere"), inbox.join("link")).unwrap();
        let err = publish(&fixture, &inbox, vec![root.clone()], scan)
            .await
            .unwrap_err();
        assert!(
            err.contains("ExternalSymlinkNotAllowed")
                || err.contains("External symlink not allowed"),
            "scan={scan}: {err}"
        );
    }
}

/// Defence in depth: the canonical target is checked, so a root containing
/// the inbox base (other users' inboxes) still cannot publish it, and
/// Citadel's in-progress entries (`.citadel-*`, another publish's
/// half-written data) are refused under any root. A published dataset in a
/// destination listed as a link source is readable (decision 28).
#[tokio::test]
async fn forbidden_areas_win_over_roots() {
    let fixture = TestFixture::new();
    fs::create_dir_all(fixture.protected_base.join("dataset")).unwrap();
    fs::write(fixture.protected_base.join("dataset/f"), "published").unwrap();
    let in_progress = fixture.protected_base.join("next.citadel-transfer-1-abc");
    fs::create_dir_all(&in_progress).unwrap();
    fs::write(in_progress.join("f"), "half").unwrap();
    let other_inbox = fixture.inbox_base.join("someone-else");
    fs::create_dir_all(&other_inbox).unwrap();
    fs::write(other_inbox.join("f"), "private").unwrap();

    let links = tempfile::tempdir().unwrap();
    let warehouse_alias = links.path().join("alias");
    symlink(&fixture.protected_base, &warehouse_alias).unwrap();

    let mut config = fixture.config.clone();
    config.inbox.external_symlink_roots = vec![
        warehouse_alias.clone(),
        fixture.inbox_base.parent().unwrap().to_path_buf(),
    ];
    let policy = ExternalPolicy::for_config(&config).await;
    let canonical = |p: PathBuf| fs::canonicalize(p).unwrap();
    assert!(policy.allows(&canonical(fixture.protected_base.join("dataset/f"))));
    assert!(!policy.allows(&canonical(in_progress.join("f"))));
    assert!(!policy.allows(&canonical(other_inbox.join("f"))));

    // And end to end through a symlink in an inbox: the in-progress file is
    // refused.
    let inbox = fixture.inbox_base.join("mine");
    fs::create_dir_all(&inbox).unwrap();
    symlink(
        warehouse_alias.join("next.citadel-transfer-1-abc/f"),
        inbox.join("link"),
    )
    .unwrap();
    assert!(
        publish(
            &fixture,
            &inbox,
            config.inbox.external_symlink_roots.clone(),
            false
        )
        .await
        .is_err()
    );
}

/// A root that does not exist (not mounted) grants nothing.
#[tokio::test]
async fn missing_root_grants_nothing() {
    let mut config = CitadelConfig::default();
    config.inbox.external_symlink_roots = vec![PathBuf::from("/nonexistent/citadel-root")];
    let policy = ExternalPolicy::for_config(&config).await;
    assert!(!policy.allows(std::path::Path::new("/nonexistent/citadel-root/x")));
}

#[test]
fn root_syntax_is_strict() {
    assert_eq!(
        parse_external_roots(" /data/a , /data/b ,").unwrap(),
        vec![PathBuf::from("/data/a"), PathBuf::from("/data/b")]
    );
    for bad in ["data/a", "/data/../etc", "/data/./a", "/", "/data/a,b/c"] {
        // ("/data/a,b/c" splits into "/data/a" and "b/c", which is relative.)
        assert!(parse_external_roots(bad).is_err(), "{bad}");
    }
}

/// Roots may not equal, contain or lie inside the inbox base, the warehouse
/// or Citadel's own job paths.
#[test]
fn roots_may_not_overlap_citadel_areas() {
    let base = CitadelConfig {
        inbox_base_path: "/data/inboxes".into(),
        protected_base_path: "/data/warehouse".into(),
        ..CitadelConfig::default()
    };
    let with = |root: &str| {
        let mut c = base.clone();
        c.inbox.external_symlink_roots = vec![PathBuf::from(root)];
        c.validate_external_roots()
    };
    assert!(with("/data/user").is_ok());
    // A destination may be a link source (decision 28).
    assert!(with("/data/warehouse/sub").is_ok());
    assert!(
        with("/data/inboxes-archive").is_ok(),
        "prefix of a name is not overlap"
    );
    for bad in [
        "/data",
        "/data/inboxes",
        "/data/inboxes/x",
        "/etc/citadel",
        "/etc",
        "/run/citadel/x",
    ] {
        let err = with(bad).unwrap_err().to_string();
        assert!(err.contains("overlaps"), "{bad}: {err}");
    }
}

/// The roots reach jobs as one comma-separated variable.
#[test]
fn roots_are_forwarded_to_jobs() {
    let mut config = CitadelConfig::default();
    let vars: std::collections::HashMap<_, _> = config.inbox_env_vars().into_iter().collect();
    assert!(!vars.contains_key("CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS"));
    assert!(!vars.contains_key("CITADEL_INBOX_ALLOW_EXTERNAL_SYMLINKS"));
    config.inbox.external_symlink_roots = vec!["/data/a".into(), "/data/b".into()];
    let vars: std::collections::HashMap<_, _> = config.inbox_env_vars().into_iter().collect();
    assert_eq!(
        vars["CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS"],
        "/data/a,/data/b"
    );
}
