//! Taking ownership of an inbox (`storage::ownership`, DESIGN_GOALS F11).
//!
//! These run unprivileged. A process may "chown" a file to its own uid and
//! gid, so with `service_uid` = our uid the walk runs for real; a different
//! `owner_uid`/`service_uid` exercises the foreign-owner and permission
//! paths. As root every chown succeeds, so the tests that rely on a refused
//! chown are skipped there.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use crate::config::{InboxOwnership, parse_inbox_ownership, parse_service_id};
use crate::storage::ownership::{
    FOREIGN_OWNER_CODE, HARD_LINK_CODE, INVALID_FILE_NAME_CODE, NOT_A_DIRECTORY_CODE,
    OWNERSHIP_FAILED_CODE, OwnershipMode, OwnershipReport, OwnershipSpec, OwnershipSummary,
    SPECIAL_FILE_CODE, check_taken_over, read_report, take_ownership, write_report,
};

fn uid() -> u32 {
    // SAFETY: getuid/getgid have no preconditions and cannot fail.
    unsafe { nix::libc::getuid() }
}
fn gid() -> u32 {
    // SAFETY: as above.
    unsafe { nix::libc::getgid() }
}
fn is_root() -> bool {
    uid() == 0
}

/// We are the service account; the inbox belongs to `owner_uid`.
fn spec(owner_uid: u32, mode: OwnershipMode) -> OwnershipSpec {
    OwnershipSpec {
        owner_uid,
        service_uid: uid(),
        service_gid: gid(),
        mode,
    }
}

/// `inbox/{a.txt, sub/b.txt, sub/deep/c.txt, link -> /etc/passwd}`.
fn inbox() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let inbox = root.path().join("inbox");
    fs::create_dir_all(inbox.join("sub/deep")).unwrap();
    fs::write(inbox.join("a.txt"), "a").unwrap();
    fs::write(inbox.join("sub/b.txt"), "b").unwrap();
    fs::write(inbox.join("sub/deep/c.txt"), "c").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", inbox.join("link")).unwrap();
    (root, inbox)
}

fn code(
    result: Result<OwnershipSummary, crate::storage::ownership::OwnershipError>,
) -> &'static str {
    result.expect_err("expected the walk to refuse").code()
}

/// Entries owned by the service already (a rerun, or here: us) pass, and
/// every entry is visited; nothing needs changing.
#[test]
fn walk_visits_everything_and_is_idempotent() {
    let (_root, inbox) = inbox();
    let s = spec(uid().wrapping_add(1), OwnershipMode::Publish);
    let first = take_ownership(&inbox, &s).unwrap();
    assert_eq!(first.entries, 7, "inbox, a, sub, b, deep, c, link");
    assert_eq!((first.changed, first.skipped), (0, 0));
    assert_eq!(take_ownership(&inbox, &s).unwrap(), first);
}

/// Symlinks are judged (and chowned) themselves, never their targets: a
/// link to a root-owned file is not a foreign entry.
#[test]
fn symlinks_are_not_followed() {
    let (_root, inbox) = inbox();
    assert_eq!(fs::metadata("/etc/passwd").map(|m| m.uid()).ok(), Some(0));
    take_ownership(&inbox, &spec(uid(), OwnershipMode::Publish)).unwrap();
}

/// A missing inbox is done (rerun after removal; delete of an inbox whose
/// create failed); a file where the inbox should be is refused.
#[test]
fn missing_inbox_is_success_and_non_directory_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("gone");
    let s = spec(uid(), OwnershipMode::Delete);
    assert_eq!(
        take_ownership(&missing, &s).unwrap(),
        OwnershipSummary::default()
    );

    let file = root.path().join("file");
    fs::write(&file, "x").unwrap();
    assert_eq!(code(take_ownership(&file, &s)), NOT_A_DIRECTORY_CODE);
}

/// A hard-linked file fails a publish (chowning it would take over the
/// other link's file) and is left alone by a delete.
#[test]
fn hard_links_fail_publish_and_are_skipped_by_delete() {
    let (root, inbox) = inbox();
    fs::hard_link(inbox.join("sub/b.txt"), root.path().join("outside")).unwrap();

    assert_eq!(
        code(take_ownership(&inbox, &spec(uid(), OwnershipMode::Publish))),
        HARD_LINK_CODE
    );
    let summary = take_ownership(&inbox, &spec(uid(), OwnershipMode::Delete)).unwrap();
    assert_eq!(summary.skipped, 1);
}

/// FIFOs (and sockets, devices) fail a publish and are skipped by a delete.
#[test]
fn special_files_fail_publish_and_are_skipped_by_delete() {
    let (_root, inbox) = inbox();
    nix::unistd::mkfifo(&inbox.join("sub/fifo"), nix::sys::stat::Mode::S_IRWXU).unwrap();

    assert_eq!(
        code(take_ownership(&inbox, &spec(uid(), OwnershipMode::Publish))),
        SPECIAL_FILE_CODE
    );
    let summary = take_ownership(&inbox, &spec(uid(), OwnershipMode::Delete)).unwrap();
    assert_eq!(summary.skipped, 1);
}

/// Names that are not UTF-8 or contain control characters fail a publish
/// (they would be mangled in reports or forge log lines); a delete takes
/// them.
#[test]
fn bad_names_fail_publish_but_not_delete() {
    use std::os::unix::ffi::OsStrExt;
    for name in [&b"line\nbreak"[..], b"esc\x1b[31m", b"latin1-\xe9"] {
        let (_root, inbox) = inbox();
        fs::write(
            inbox.join("sub").join(std::ffi::OsStr::from_bytes(name)),
            "x",
        )
        .unwrap();
        assert_eq!(
            code(take_ownership(&inbox, &spec(uid(), OwnershipMode::Publish))),
            INVALID_FILE_NAME_CODE,
            "{name:?}"
        );
        take_ownership(&inbox, &spec(uid(), OwnershipMode::Delete)).unwrap();
    }
}

/// Entries owned by neither the inbox owner nor the service account fail a
/// publish. (Here: everything is ours, and we claim to be neither.)
#[test]
fn foreign_owner_fails_publish() {
    let other = uid().wrapping_add(1);
    let s = OwnershipSpec {
        owner_uid: other,
        service_uid: uid().wrapping_add(2),
        service_gid: gid(),
        mode: OwnershipMode::Publish,
    };
    let (_root, inbox) = inbox();
    assert_eq!(code(take_ownership(&inbox, &s)), FOREIGN_OWNER_CODE);
}

/// A chown the process may not do (no `CAP_CHOWN`) is an I/O failure with
/// its own code, not a silent success.
#[test]
fn refused_chown_is_ownership_failed() {
    if is_root() {
        eprintln!("skipped: root may chown anything");
        return;
    }
    let (_root, inbox) = inbox();
    let s = OwnershipSpec {
        owner_uid: uid(),
        service_uid: uid().wrapping_add(1),
        service_gid: gid(),
        mode: OwnershipMode::Publish,
    };
    assert_eq!(code(take_ownership(&inbox, &s)), OWNERSHIP_FAILED_CODE);
}

fn mode(path: &std::path::Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

/// The walk makes directories 0700 and (publish) files 0600 before it lists
/// them, so a user cannot lock the job out with mode 0000 and cannot keep
/// write access through group/other bits. A directory the user made 0000 is
/// entered without relying on CAP_DAC_READ_SEARCH.
#[test]
fn publish_fixes_modes() {
    let (_root, inbox) = inbox();
    fs::set_permissions(
        inbox.join("sub/deep/c.txt"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    fs::set_permissions(inbox.join("a.txt"), fs::Permissions::from_mode(0o4777)).unwrap();
    fs::set_permissions(inbox.join("sub/deep"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(inbox.join("sub"), fs::Permissions::from_mode(0o3777)).unwrap();
    fs::set_permissions(&inbox, fs::Permissions::from_mode(0o777)).unwrap();

    let summary = take_ownership(&inbox, &spec(uid(), OwnershipMode::Publish)).unwrap();
    assert_eq!(summary.entries, 7);

    assert_eq!(mode(&inbox), 0o700);
    assert_eq!(mode(&inbox.join("sub")), 0o700, "setgid/sticky cleared");
    assert_eq!(mode(&inbox.join("sub/deep")), 0o700);
    assert_eq!(mode(&inbox.join("a.txt")), 0o600, "setuid cleared");
    assert_eq!(mode(&inbox.join("sub/deep/c.txt")), 0o600);
    assert_eq!(
        fs::read_to_string(inbox.join("sub/deep/c.txt")).unwrap(),
        "c"
    );
}

/// A delete only needs directories writable; file modes are left alone.
#[test]
fn delete_fixes_directories_only() {
    let (_root, inbox) = inbox();
    fs::set_permissions(inbox.join("a.txt"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(inbox.join("sub"), fs::Permissions::from_mode(0o500)).unwrap();

    take_ownership(&inbox, &spec(uid(), OwnershipMode::Delete)).unwrap();

    assert_eq!(mode(&inbox.join("sub")), 0o700);
    assert_eq!(mode(&inbox.join("a.txt")), 0o444);
}

/// Architecture decision 23: a directory the user made world-writable must not
/// stay writable for them after the take-over. Run as root, with the inbox
/// owned by an unprivileged "user" who then tries to add an entry; skipped
/// otherwise (an unprivileged test cannot change owners or act as another
/// user).
#[test]
fn world_writable_directory_is_frozen() {
    if !is_root() {
        eprintln!("skipped: needs root to act as another user");
        return;
    }
    const USER: u32 = 54321;
    const SERVICE: u32 = 54322;
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let inbox = root.path().join("inbox");
    fs::create_dir_all(inbox.join("sub")).unwrap();
    for dir in [&inbox, &inbox.join("sub")] {
        std::os::unix::fs::chown(dir, Some(USER), Some(USER)).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o777)).unwrap();
    }

    let spec = OwnershipSpec {
        owner_uid: USER,
        service_uid: SERVICE,
        service_gid: SERVICE,
        mode: OwnershipMode::Publish,
    };
    take_ownership(&inbox, &spec).unwrap();
    assert_eq!(mode(&inbox.join("sub")), 0o700);
    assert_eq!(fs::metadata(inbox.join("sub")).unwrap().uid(), SERVICE);

    // As the user (in a child, so this test process keeps its ids): adding
    // an entry is refused.
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "exec setpriv --reuid={USER} --regid={USER} --clear-groups touch {}",
            inbox.join("sub/planted").display()
        ))
        .status()
        .unwrap();
    assert!(!status.success(), "the user could still write");
    assert!(!inbox.join("sub/planted").exists());
}

/// Architecture decision 23: a symlink to a directory is never walked, not even
/// in delete mode (which chowns every directory it reaches).
#[test]
fn symlinked_directory_is_not_walked() {
    let (root, inbox) = inbox();
    let elsewhere = root.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("x"), "x").unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, inbox.join("sub/dirlink")).unwrap();

    let summary = take_ownership(&inbox, &spec(uid(), OwnershipMode::Delete)).unwrap();
    assert_eq!(summary.entries, 8, "the link counts, its target does not");
    assert_eq!(mode(&elsewhere), 0o755, "target directory untouched");
}

/// The inbox itself is refused when it is a symlink, even to a directory.
#[test]
fn symlinked_inbox_is_refused() {
    let (root, inbox) = inbox();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&inbox, &link).unwrap();
    assert_eq!(
        code(take_ownership(&link, &spec(uid(), OwnershipMode::Delete))),
        NOT_A_DIRECTORY_CODE
    );
}

/// The main container refuses an inbox it does not own (the take-over did
/// not happen); a missing inbox is fine.
#[test]
fn check_taken_over_requires_service_owned_inbox() {
    let (root, inbox) = inbox();
    check_taken_over(&inbox, uid()).unwrap();
    assert!(check_taken_over(&inbox, uid().wrapping_add(1)).is_err());
    assert!(check_taken_over(&inbox.join("a.txt"), uid()).is_err());
    check_taken_over(&root.path().join("gone"), uid()).unwrap();
}

#[test]
fn report_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ownership.json");

    let ok = OwnershipReport::from_result(&Ok(OwnershipSummary {
        entries: 3,
        changed: 2,
        skipped: 0,
    }));
    write_report(&path, &ok).unwrap();
    assert_eq!(read_report(&path).unwrap(), ok);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o644,
        "readable by the main container's uid"
    );

    let (_root, inbox) = self::inbox();
    let err = take_ownership(&inbox.join("a.txt"), &spec(uid(), OwnershipMode::Publish));
    let failed = OwnershipReport::from_result(&err);
    assert!(!failed.ok);
    assert_eq!(failed.code.as_deref(), Some(NOT_A_DIRECTORY_CODE));

    assert!(read_report(&dir.path().join("missing.json")).is_err());
    fs::write(&path, "{not json").unwrap();
    assert!(read_report(&path).is_err());
}

#[test]
fn mode_for_job_type() {
    assert_eq!(
        OwnershipMode::for_job_type("publish_inbox"),
        Some(OwnershipMode::Publish)
    );
    assert_eq!(
        OwnershipMode::for_job_type("delete_inbox"),
        Some(OwnershipMode::Delete)
    );
    assert_eq!(OwnershipMode::for_job_type("other"), None);
}

/// `off` only in testing mode; ids are non-zero numbers.
#[test]
fn ownership_settings_parse() {
    assert_eq!(
        parse_inbox_ownership("enforce", false).unwrap(),
        InboxOwnership::Enforce
    );
    assert_eq!(
        parse_inbox_ownership(" OFF ", true).unwrap(),
        InboxOwnership::Off
    );
    let err = parse_inbox_ownership("off", false).unwrap_err().to_string();
    assert!(
        err.contains("CITADEL_INBOX_OWNERSHIP") && err.contains("testing"),
        "{err}"
    );
    assert!(parse_inbox_ownership("maybe", true).is_err());

    assert_eq!(
        parse_service_id("CITADEL_SERVICE_UID", "1000").unwrap(),
        1000
    );
    for bad in ["0", "-1", "x", ""] {
        assert!(
            parse_service_id("CITADEL_SERVICE_UID", bad).is_err(),
            "{bad:?}"
        );
    }
}

/// Jobs get the ownership settings; with `off` they also get testing mode,
/// or their own config load would reject `off`.
#[test]
fn inbox_env_vars_carry_ownership() {
    let mut config = crate::config::CitadelConfig::default();
    let vars: std::collections::HashMap<_, _> = config.inbox_env_vars().into_iter().collect();
    assert_eq!(vars["CITADEL_INBOX_OWNERSHIP"], "enforce");
    assert_eq!(vars["CITADEL_SERVICE_UID"], "1000");
    assert_eq!(vars["CITADEL_SERVICE_GID"], "1000");
    // The accepted owner ids reach the take-over step.
    assert_eq!(vars["CITADEL_OWNER_MIN_ID"], "1000");
    assert_eq!(vars["CITADEL_OWNER_MAX_ID"], "65533");
    assert!(!vars.contains_key(common::config::TESTING_MODE_VAR));

    config.inbox_ownership = InboxOwnership::Off;
    let vars: std::collections::HashMap<_, _> = config.inbox_env_vars().into_iter().collect();
    assert_eq!(vars["CITADEL_INBOX_OWNERSHIP"], "off");
    assert_eq!(vars[common::config::TESTING_MODE_VAR], "1");
}

/// Take-ownership codes become the inbox's failure code at Barbican.
#[test]
fn ownership_codes_are_forwarded_to_barbican() {
    use crate::jobs::finish::forwarded_failure_code;
    for code in crate::storage::ownership::OWNERSHIP_FAILURE_CODES {
        assert_eq!(forwarded_failure_code(code), Some(code));
    }
    assert_eq!(
        forwarded_failure_code("too_many_interruptions"),
        Some("too_many_interruptions")
    );
    assert_eq!(forwarded_failure_code("job_execution_failed"), None);
}
