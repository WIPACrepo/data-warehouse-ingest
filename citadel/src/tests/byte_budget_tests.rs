//! Byte budget of a publish (architecture decision 26): the smaller of the
//! global cap and the declared size plus tolerance, checked early from the
//! scan and enforced on the bytes actually written.

use std::fs;
use std::os::unix::fs::symlink;

use super::test_utils::TestFixture;
use crate::config::InboxConfig;
use crate::storage::transfer::{
    AuditContext, ByteBudget, ByteLimitKind, TransferError, transfer_files,
};

fn inbox_config(global: Option<u64>, declared: Option<u64>) -> InboxConfig {
    InboxConfig {
        max_total_bytes: global,
        declared_size: declared,
        ..InboxConfig::default()
    }
}

#[test]
fn budget_is_the_smaller_limit() {
    let budget = |g, d| ByteBudget::for_inbox(&inbox_config(g, d));
    assert_eq!(budget(None, None), None);
    assert_eq!(
        budget(Some(1000), None),
        Some(ByteBudget {
            limit: 1000,
            kind: ByteLimitKind::Global
        })
    );
    // Declared 100 + 10 % = 110 < 1000.
    assert_eq!(
        budget(Some(1000), Some(100)),
        Some(ByteBudget {
            limit: 110,
            kind: ByteLimitKind::Declared
        })
    );
    // Declared over the cap: the cap wins.
    assert_eq!(
        budget(Some(1000), Some(5000)).unwrap().kind,
        ByteLimitKind::Global
    );
    // Tolerance rounds up and cannot overflow.
    assert_eq!(budget(None, Some(1)).unwrap().limit, 2);
    assert_eq!(budget(None, Some(u64::MAX)).unwrap().limit, u64::MAX);
    let mut cfg = inbox_config(None, Some(100));
    cfg.declared_size_tolerance_percent = 0;
    assert_eq!(ByteBudget::for_inbox(&cfg).unwrap().limit, 100);
}

#[test]
fn codes_name_the_limit() {
    let global = ByteBudget {
        limit: 1,
        kind: ByteLimitKind::Global,
    };
    let declared = ByteBudget {
        limit: 1,
        kind: ByteLimitKind::Declared,
    };
    assert_eq!(global.code(), "max_total_bytes_exceeded");
    assert_eq!(declared.code(), "declared_size_exceeded");
    for code in [global.code(), declared.code()] {
        assert_eq!(
            crate::jobs::finish::forwarded_failure_code(code),
            Some(code)
        );
    }
}

fn byte_limit(err: TransferError) -> ByteBudget {
    let errors = match err {
        TransferError::TransferFailed { errors, .. } => errors,
        other => vec![other],
    };
    errors
        .into_iter()
        .find_map(|e| match e {
            TransferError::ByteLimitExceeded(b) => Some(b),
            _ => None,
        })
        .expect("a ByteLimitExceeded error")
}

/// `inbox/{a, b}` with 1000 bytes each, plus `inbox/dir/c` (1000 bytes)
/// reachable a second time through `inbox/link -> dir`.
fn inbox(fixture: &TestFixture) -> std::path::PathBuf {
    let inbox = fixture.inbox_base.join("budget");
    fs::create_dir_all(inbox.join("dir")).unwrap();
    for name in ["a", "b", "dir/c"] {
        fs::write(inbox.join(name), vec![b'x'; 1000]).unwrap();
    }
    symlink("dir", inbox.join("link")).unwrap();
    inbox
}

async fn publish(
    fixture: &TestFixture,
    scan: bool,
    global: Option<u64>,
    declared: Option<u64>,
) -> Result<u64, TransferError> {
    let inbox = inbox(fixture);
    let mut cfg = fixture.config.clone();
    cfg.inbox.pre_transfer_integrity_scan = scan;
    cfg.inbox.max_total_bytes = global;
    cfg.inbox.declared_size = declared;
    let dest = fixture.protected_base.join("budget");
    transfer_files(&inbox, &dest, &cfg, 2, 1, AuditContext::new(None, None))
        .await
        .map(|r| r.total_bytes)
}

/// Within budget: everything is copied, including the symlinked duplicate
/// (4000 bytes written).
#[tokio::test]
async fn within_budget_publishes() {
    let fixture = TestFixture::new();
    let written = publish(&fixture, true, Some(4000), None).await.unwrap();
    assert_eq!(written, 4000);
}

/// The scan's total (3000: the symlinked directory counted once) already
/// exceeds the budget: refused before anything is copied.
#[tokio::test]
async fn scan_refuses_early() {
    let fixture = TestFixture::new();
    let err = publish(&fixture, true, Some(2500), None).await.unwrap_err();
    assert_eq!(byte_limit(err).limit, 2500);
    assert!(!fixture.protected_base.join("budget").exists());
}

/// The scan's total (3000) fits, but the copy writes 4000 (the directory
/// behind the symlink is copied twice): the copy loop stops it. Nothing is
/// committed.
#[tokio::test]
async fn copy_loop_catches_what_the_scan_undercounts() {
    let fixture = TestFixture::new();
    let err = publish(&fixture, true, Some(3500), None).await.unwrap_err();
    assert_eq!(byte_limit(err).kind, ByteLimitKind::Global);
    assert!(!fixture.protected_base.join("budget").exists());
}

/// Without the scan only the copy loop protects; the declared size is the
/// tighter limit here (1000 + 10 % = 1100).
#[tokio::test]
async fn declared_size_without_scan() {
    let fixture = TestFixture::new();
    let err = publish(&fixture, false, Some(1_000_000), Some(1000))
        .await
        .unwrap_err();
    let budget = byte_limit(err);
    assert_eq!(budget.kind, ByteLimitKind::Declared);
    assert_eq!(budget.limit, 1100);
}

/// Production requires the global cap; testing mode may leave it unset.
#[test]
fn cap_required_in_production() {
    let mut config = crate::config::CitadelConfig::default();
    assert!(config.validate_byte_cap(true).is_ok());
    let err = config.validate_byte_cap(false).unwrap_err().to_string();
    assert!(err.contains("CITADEL_INBOX_MAX_TOTAL_BYTES"), "{err}");
    config.inbox.max_total_bytes = Some(1);
    assert!(config.validate_byte_cap(false).is_ok());
    assert!(crate::config::parse_max_total_bytes("0").is_err());
    assert!(crate::config::parse_max_total_bytes("x").is_err());
    assert_eq!(crate::config::parse_max_total_bytes(" 42 ").unwrap(), 42);
}

/// The cap and tolerance reach the job; the declared size is per publish.
#[test]
fn settings_are_forwarded_to_jobs() {
    let mut config = crate::config::CitadelConfig::default();
    let vars: std::collections::HashMap<_, _> = config.inbox_env_vars().into_iter().collect();
    assert!(!vars.contains_key("CITADEL_INBOX_MAX_TOTAL_BYTES"));
    assert_eq!(vars["CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT"], "10");
    config.inbox.max_total_bytes = Some(123);
    let vars: std::collections::HashMap<_, _> = config.inbox_env_vars().into_iter().collect();
    assert_eq!(vars["CITADEL_INBOX_MAX_TOTAL_BYTES"], "123");
}
