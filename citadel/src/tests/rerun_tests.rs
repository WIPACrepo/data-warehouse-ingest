//! A transfer reruns safely after its pod was stopped by the cluster
//! (REVIEW.md rev. 2, B16): whatever the previous run left is cleaned up or
//! completed, never duplicated or lost.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::test_utils::TestFixture;
use crate::storage::transfer::{AuditContext, RESERVED_INFIX, commit_marker_path, transfer_files};

struct Run {
    fixture: TestFixture,
    inbox: PathBuf,
    warehouse: PathBuf,
}

impl Run {
    /// An inbox with two files and a destination path under the protected
    /// base (atomic transfer on, integrity scan off).
    fn new() -> Self {
        let mut fixture = TestFixture::new();
        fixture.config.inbox.pre_transfer_integrity_scan = false;
        assert!(fixture.config.inbox.atomic_transfer);
        let inbox = fixture.inbox_base.join("inbox");
        fs::create_dir_all(inbox.join("sub")).unwrap();
        fs::write(inbox.join("a.txt"), "aaa").unwrap();
        fs::write(inbox.join("sub/b.txt"), "bb").unwrap();
        let warehouse = fixture.protected_base.join("exp/run1");
        fs::create_dir_all(warehouse.parent().unwrap()).unwrap();
        Self {
            fixture,
            inbox,
            warehouse,
        }
    }

    async fn transfer(
        &self,
    ) -> crate::storage::transfer::Result<crate::storage::transfer::TransferResult> {
        transfer_files(
            &self.inbox,
            &self.warehouse,
            &self.fixture.config,
            2,
            1,
            AuditContext::new(None, None),
        )
        .await
    }

    /// Names next to the destination that use the reserved infix.
    fn leftovers(&self) -> Vec<String> {
        fs::read_dir(self.warehouse.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(RESERVED_INFIX))
            .collect()
    }
}

fn lock_read_only(dir: &Path) {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
}

/// A normal run leaves no temp dir and no commit marker.
#[tokio::test]
async fn test_successful_run_leaves_no_bookkeeping() {
    let r = Run::new();
    let result = r.transfer().await.unwrap();
    assert!(result.success);
    assert!(r.leftovers().is_empty(), "{:?}", r.leftovers());
    assert!(!r.inbox.exists());
}

/// Stopped before the commit: its temp dir is removed and the rerun
/// transfers everything again.
#[tokio::test]
async fn test_rerun_after_stop_before_commit() {
    let r = Run::new();
    let stale = r
        .warehouse
        .parent()
        .unwrap()
        .join(format!("run1{RESERVED_INFIX}transfer-1-2"));
    fs::create_dir_all(stale.join("half")).unwrap();
    fs::write(stale.join("half/a.txt"), "a").unwrap();
    lock_read_only(&r.inbox); // the stopped run never unlocked it

    let result = r.transfer().await.unwrap();

    assert!(result.success);
    assert_eq!(result.files_transferred.len(), 2);
    assert_eq!(
        fs::read_to_string(r.warehouse.join("sub/b.txt")).unwrap(),
        "bb"
    );
    assert!(r.leftovers().is_empty(), "{:?}", r.leftovers());
    assert!(
        !r.inbox.exists(),
        "cleanup must work on a previously locked inbox"
    );
}

/// Stopped after the commit rename, during cleanup: the rerun does not copy
/// again (the destination is not touched), finishes the cleanup and reports
/// the committed files.
#[tokio::test]
async fn test_rerun_after_stop_during_cleanup() {
    let r = Run::new();
    // What the stopped run left: committed destination, marker, a
    // half-cleaned, still locked inbox.
    fs::create_dir_all(r.warehouse.join("sub")).unwrap();
    fs::write(r.warehouse.join("a.txt"), "aaa").unwrap();
    fs::write(r.warehouse.join("sub/b.txt"), "bb").unwrap();
    fs::remove_file(r.inbox.join("a.txt")).unwrap();
    fs::write(commit_marker_path(&r.warehouse), b"").unwrap();
    lock_read_only(&r.inbox);

    let result = r.transfer().await.unwrap();

    assert!(result.success);
    assert_eq!(result.files_transferred.len(), 2);
    assert_eq!(result.total_bytes, 5);
    assert!(!r.inbox.exists());
    assert!(r.leftovers().is_empty(), "{:?}", r.leftovers());
}

/// A marker without a destination means the rename never happened: the
/// marker is dropped and the transfer runs normally.
#[tokio::test]
async fn test_stale_marker_without_destination() {
    let r = Run::new();
    fs::write(commit_marker_path(&r.warehouse), b"").unwrap();

    let result = r.transfer().await.unwrap();

    assert!(result.success);
    assert_eq!(
        fs::read_to_string(r.warehouse.join("a.txt")).unwrap(),
        "aaa"
    );
    assert!(r.leftovers().is_empty(), "{:?}", r.leftovers());
}

/// A commit that cannot happen (non-empty destination) removes its temp dir
/// and marker (B20) and leaves the inbox intact.
#[tokio::test]
async fn test_failed_commit_cleans_up() {
    let r = Run::new();
    fs::create_dir_all(&r.warehouse).unwrap();
    fs::write(r.warehouse.join("someone-elses.txt"), "x").unwrap();

    assert!(r.transfer().await.is_err());

    assert!(r.leftovers().is_empty(), "{:?}", r.leftovers());
    assert!(r.inbox.join("a.txt").exists());
}

// ── Cleanup after the commit never fails the transfer ──────────────────────

/// An inbox that is already gone counts as cleaned up.
#[tokio::test]
async fn test_cleanup_of_missing_inbox_is_complete() {
    let dir = tempfile::tempdir().unwrap();
    let problems = crate::storage::transfer::cleanup_source(&dir.path().join("gone"), &[]).await;
    assert!(problems.is_empty(), "{problems:?}");
}

/// Files that cannot be removed after the commit leave the transfer
/// successful (the data is published), with `partial_cleanup_completed =
/// false`, an `InboxCleanupIncomplete` entry, and no commit marker left.
#[tokio::test]
async fn test_incomplete_cleanup_is_reported_not_failed() {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { nix::libc::geteuid() } == 0 {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let r = Run::new();
    // A read-only subdirectory: readable for the copy, not removable after.
    fs::set_permissions(r.inbox.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();

    let result = r.transfer().await;

    // Restore so the temp dir can be removed.
    let _ = fs::set_permissions(r.inbox.join("sub"), fs::Permissions::from_mode(0o755));
    let result = result.expect("a committed transfer must not fail on cleanup");
    assert!(result.success);
    assert!(!result.partial_cleanup_completed);
    assert!(
        result.errors.iter().any(|e| matches!(
            e,
            crate::storage::transfer::TransferError::InboxCleanupIncomplete(_)
        )),
        "{:?}",
        result.errors
    );
    assert_eq!(
        fs::read_to_string(r.warehouse.join("sub/b.txt")).unwrap(),
        "bb"
    );
    assert!(r.leftovers().is_empty(), "{:?}", r.leftovers());
}
