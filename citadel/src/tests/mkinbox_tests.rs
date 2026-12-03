//! `citadel-mkinbox` (storage::mkinbox, DESIGN_GOALS F11).
//!
//! Unprivileged: "chown" to our own uid/gid is allowed, so the real
//! `fchownat` path runs with the target = us; the refusal paths use other
//! uids. The trusted config owner is our uid instead of root.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::storage::mkinbox::{
    MkinboxArgs, MkinboxError, chown_inbox, exit, load_config, parse_args, parse_config, run,
};

fn ids() -> (u32, u32) {
    // SAFETY: getuid/getgid have no preconditions and cannot fail.
    unsafe { (nix::libc::getuid(), nix::libc::getgid()) }
}

const ID: &str = "65a1b2c3d4e5f6a7b8c9d0e1";

fn args(uid: u32, gid: u32) -> MkinboxArgs {
    MkinboxArgs {
        inbox_id: ID.to_string(),
        uid,
        gid,
    }
}

/// An inbox base with one new inbox, both ours (as Citadel would make them).
fn base() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(ID)).unwrap();
    dir
}

#[test]
fn config_parsing() {
    let p = Path::new("/c");
    let c = parse_config(p, "# comment\ninbox_base = /srv/inboxes\n\nmin_id=2000\n").unwrap();
    assert_eq!(c.inbox_base, Path::new("/srv/inboxes"));
    assert_eq!(c.min_id, 2000);
    assert_eq!(parse_config(p, "inbox_base=/x").unwrap().min_id, 1000);
    assert_eq!(parse_config(p, "inbox_base=/x").unwrap().max_id, 65533);
    assert_eq!(
        parse_config(p, "inbox_base=/x\nmax_id=2000000")
            .unwrap()
            .max_id,
        2_000_000
    );

    for bad in [
        "",                            // no inbox_base
        "inbox_base = relative",       // not absolute
        "inbox_base=/x\nmin_id=0",     // zero
        "inbox_base=/x\nmax_id=999",   // below min_id
        "inbox_base=/x\nmax_id=-1",    // not a number
        "inbox_base=/x\nprotected=/y", // unknown key
        "inbox_base /x",               // not key = value
    ] {
        let err = parse_config(p, bad).unwrap_err();
        assert_eq!(err.exit_code(), exit::CONFIG, "{bad:?}: {err}");
    }
}

/// The configuration must be a file owned by the trusted uid and not
/// writable by group or others.
#[test]
fn config_file_must_be_trusted() {
    let (uid, _) = ids();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mkinbox.conf");
    fs::write(&path, "inbox_base = /srv/inboxes\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_config(&path, uid).is_ok());

    // Wrong owner (we are not uid+1).
    assert_eq!(
        load_config(&path, uid.wrapping_add(1))
            .unwrap_err()
            .exit_code(),
        exit::CONFIG
    );
    // Group-writable.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
    assert!(
        load_config(&path, uid)
            .unwrap_err()
            .to_string()
            .contains("writable")
    );
    // Missing, or a directory.
    assert!(load_config(&dir.path().join("none"), uid).is_err());
    assert!(load_config(dir.path(), uid).is_err());

    // A symlink to a trusted file is not followed.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let link = dir.path().join("link.conf");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert_eq!(
        load_config(&link, uid).unwrap_err().exit_code(),
        exit::CONFIG
    );

    // A directory others may write (without the sticky bit) could have the
    // file swapped: refused. With the sticky bit (like /tmp) it is fine.
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let err = load_config(&path, uid).unwrap_err().to_string();
    assert!(err.contains("directory"), "{err}");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o1777)).unwrap();
    assert!(load_config(&path, uid).is_ok());
}

#[test]
fn argument_validation() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(
        parse_args(&s(&[ID, "5000", "5001"]), common::ids::IdRange::default()).unwrap(),
        args(5000, 5001)
    );
    for bad in [
        s(&[ID, "5000"]),                                     // too few
        s(&[ID, "5000", "5000", "x"]),                        // too many
        s(&["../../protected/x00000000000", "5000", "5000"]), // path
        s(&["65A1B2C3D4E5F6A7B8C9D0E1", "5000", "5000"]),     // upper case
        s(&["65a1b2c3d4e5f6a7b8c9d0e", "5000", "5000"]),      // 23 chars
        s(&[ID, "0", "5000"]),                                // root
        s(&[ID, "5000", "999"]),                              // below minimum
        s(&[ID, "70000", "5000"]),                            // above maximum
        s(&[ID, "65534", "5000"]),                            // nobody
        s(&[ID, "5000", "4294967295"]),                       // (gid_t)-1: chown no-op
        s(&[ID, "-1", "5000"]),
        s(&[ID, "5000", "abc"]),
    ] {
        let err = parse_args(&bad, common::ids::IdRange::default()).unwrap_err();
        assert!(matches!(err, MkinboxError::Usage(_)), "{bad:?}: {err}");
        assert_eq!(err.exit_code(), exit::USAGE);
    }
}

/// The real chown path: target = us, so it is permitted unprivileged.
/// Repeating it is a no-op success.
#[test]
fn chown_own_inbox_and_retry() {
    let (uid, gid) = ids();
    let base = base();
    chown_inbox(base.path(), &args(uid, gid), uid).unwrap();
    chown_inbox(base.path(), &args(uid, gid), uid).unwrap();
}

/// Only the owner of the inbox base (the service account) may use it.
#[test]
fn caller_must_own_the_base() {
    let (uid, gid) = ids();
    let base = base();
    let err = chown_inbox(base.path(), &args(uid, gid), uid.wrapping_add(1)).unwrap_err();
    assert_eq!(err.exit_code(), exit::REFUSED, "{err}");
}

/// A symlink in place of the inbox is not followed, and a file is not a
/// directory: both refused.
#[test]
fn non_directories_are_refused() {
    let (uid, gid) = ids();
    let base = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), base.path().join(ID)).unwrap();
    let err = chown_inbox(base.path(), &args(uid, gid), uid).unwrap_err();
    assert_eq!(err.exit_code(), exit::REFUSED, "{err}");

    fs::remove_file(base.path().join(ID)).unwrap();
    fs::write(base.path().join(ID), "x").unwrap();
    let err = chown_inbox(base.path(), &args(uid, gid), uid).unwrap_err();
    assert_eq!(err.exit_code(), exit::REFUSED, "{err}");
}

/// A missing inbox, or a base that is a symlink, is an error.
#[test]
fn missing_inbox_and_symlinked_base_fail() {
    let (uid, gid) = ids();
    let base = tempfile::tempdir().unwrap();
    assert_eq!(
        chown_inbox(base.path(), &args(uid, gid), uid)
            .unwrap_err()
            .exit_code(),
        exit::IO
    );

    let real = self::base();
    let link_parent = tempfile::tempdir().unwrap();
    let link = link_parent.path().join("base");
    std::os::unix::fs::symlink(real.path(), &link).unwrap();
    assert!(chown_inbox(&link, &args(uid, gid), uid).is_err());
}

/// Without privilege a chown to someone else fails (EPERM): an I/O error,
/// never a silent success.
#[test]
fn unpermitted_chown_is_an_io_error() {
    let (uid, gid) = ids();
    if uid == 0 {
        eprintln!("skipped: root may chown anything");
        return;
    }
    let base = base();
    let err = chown_inbox(base.path(), &args(uid.wrapping_add(1), gid), uid).unwrap_err();
    assert_eq!(err.exit_code(), exit::IO, "{err}");
}

/// `run` ties it together: trusted config → arguments → chown.
#[test]
fn run_end_to_end() {
    let (uid, gid) = ids();
    let base = base();
    let conf_dir = tempfile::tempdir().unwrap();
    let conf = conf_dir.path().join("mkinbox.conf");
    fs::write(
        &conf,
        format!("inbox_base = {}\nmin_id = 1\n", base.path().display()),
    )
    .unwrap();
    fs::set_permissions(&conf, fs::Permissions::from_mode(0o644)).unwrap();
    let argv = vec![ID.to_string(), uid.to_string(), gid.to_string()];

    if uid >= 1 && gid >= 1 {
        run(&conf, uid, &argv, uid).unwrap();
    }
    // Untrusted config: nothing happens.
    assert_eq!(
        run(&conf, uid.wrapping_add(1), &argv, uid)
            .unwrap_err()
            .exit_code(),
        exit::CONFIG
    );
}

/// Citadel's startup check: a helper without the setuid bit (or not owned
/// by root) is rejected; so is a config for another base path.
#[test]
fn installation_check_rejects_non_setuid_helper() {
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("citadel-mkinbox");
    fs::write(&helper, "").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o4755)).unwrap();
    let err = crate::storage::mkinbox::check_installation(
        &helper,
        &dir.path().join("mkinbox.conf"),
        Path::new("/srv/inboxes"),
    )
    .unwrap_err();
    // Not root-owned (unprivileged test), or the config is missing (root).
    assert!(
        err.contains("root") || err.contains("mkinbox.conf"),
        "{err}"
    );
}
