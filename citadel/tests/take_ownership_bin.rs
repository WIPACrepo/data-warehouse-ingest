//! `citadel-job take-ownership` as a process (DESIGN_GOALS F11): the init
//! container's command. No services needed.
//!
//! Runs unprivileged: the inbox belongs to us and we are also the "service
//! account", so the walk succeeds without changing anything; a publish with
//! a hard-linked file is refused. Either way the process exits 0 and the
//! verdict is in the report.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

use citadel::storage::ownership::{OwnershipReport, read_report};

fn ids() -> (u32, u32) {
    // SAFETY: getuid/getgid have no preconditions and cannot fail.
    unsafe { (nix::libc::getuid(), nix::libc::getgid()) }
}

/// Run the subcommand for `inbox` and return its report.
fn run(inbox: &Path, job_type: &str, report: &Path) -> OwnershipReport {
    let (uid, gid) = ids();
    let status = Command::new(env!("CARGO_BIN_EXE_citadel-job"))
        .arg("take-ownership")
        .env_clear()
        .env("JOB_ID", "j")
        .env("JOB_TYPE", job_type)
        .env("INBOX_PATH", inbox)
        .env("INBOX_OWNER_UID", uid.to_string())
        .env("CITADEL_SERVICE_UID", uid.to_string())
        .env("CITADEL_SERVICE_GID", gid.to_string())
        .env("CITADEL_OWNERSHIP_REPORT", report)
        .status()
        .unwrap();
    assert!(status.success(), "take-ownership always exits 0: {status}");
    read_report(report).unwrap()
}

#[test]
fn take_ownership_writes_a_report() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = dir.path().join("inbox");
    std::fs::create_dir_all(inbox.join("sub")).unwrap();
    std::fs::write(inbox.join("sub/f"), "x").unwrap();
    let report = dir.path().join("ownership.json");

    let ok = run(&inbox, "publish_inbox", &report);
    assert!(ok.ok, "{ok:?}");
    assert_eq!(ok.summary.entries, 3);

    std::fs::hard_link(inbox.join("sub/f"), dir.path().join("elsewhere")).unwrap();
    let refused = run(&inbox, "publish_inbox", &report);
    assert!(!refused.ok);
    assert_eq!(refused.code.as_deref(), Some("hard_link"));

    // A delete still goes ahead (removing the link only needs the directory).
    assert!(run(&inbox, "delete_inbox", &report).ok);
}

/// Bad settings are a failed report, not a crash: the main container then
/// fails the job with `ownership_failed`.
#[test]
fn bad_configuration_is_a_failed_report() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("ownership.json");
    let status = Command::new(env!("CARGO_BIN_EXE_citadel-job"))
        .arg("take-ownership")
        .env_clear()
        .env("JOB_TYPE", "publish_inbox")
        .env("INBOX_PATH", dir.path())
        .env("CITADEL_OWNERSHIP_REPORT", &report)
        .status()
        .unwrap();
    assert!(status.success());
    let report = read_report(&report).unwrap();
    assert!(!report.ok);
    assert_eq!(report.code.as_deref(), Some("ownership_failed"));
    assert!(report.message.unwrap().contains("INBOX_OWNER_UID"));
}
