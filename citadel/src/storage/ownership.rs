//! Taking ownership of an inbox before a publish or delete (DESIGN_GOALS
//! F11, Citadel architecture decision 23).
//!
//! While an inbox is open, its owner (the user) owns the files they upload.
//! When a publish or delete starts, the job first makes the whole inbox tree
//! owned by Citadel's service account, with modes that leave the user no
//! access. From then on the user cannot change anything in it, so the
//! publish copies exactly what the scan approved.
//!
//! # Who runs what
//!
//! - [`take_ownership`] runs in the job pod's **init container** (`citadel-job
//!   take-ownership`), as uid 0 with only `CAP_CHOWN`, `CAP_FOWNER` and
//!   `CAP_DAC_READ_SEARCH`. It changes owners **and** modes, always exits 0
//!   and writes an [`OwnershipReport`] to a shared `emptyDir`.
//! - The **main container** (service uid, no capabilities) reads the report
//!   ([`read_report`]) and checks that the inbox is service-owned
//!   ([`check_taken_over`]). It changes nothing itself.
//!
//! # Walk rules
//!
//! The walk works on **file descriptors**, never on paths below the inbox,
//! and **freezes each directory before it lists it**:
//!
//! 1. judge the directory from its parent's listing (`fstatat(parent_fd,
//!    name, AT_SYMLINK_NOFOLLOW)`);
//! 2. `fchownat` it to the service account and `fchmodat` it to
//!    [`DIR_MODE`] (`0700`), both relative to the parent's descriptor and
//!    with `AT_SYMLINK_NOFOLLOW`;
//! 3. open it with `openat(parent_fd, name, O_DIRECTORY | O_NOFOLLOW)`,
//!    check the descriptor's `(dev, ino)` against step 1, and list it
//!    through that descriptor; each entry is again judged with `fstatat`.
//!
//! After step 2 the user can no longer add, remove or rename entries in the
//! directory (they neither own it nor have any permission bit on it). Its
//! parent was frozen the same way before it was listed, so the name used in
//! steps 2 and 3 cannot be swapped either, and every `*at` call acts on the
//! entry that was judged. Nothing is followed: symlinks are changed
//! themselves.
//!
//! A chown alone does **not** freeze a directory: it keeps the mode bits,
//! so a directory the user had made `0777` would stay writable for them,
//! and they could swap a sub-directory for a symlink between the check and
//! the listing. The root init container would then walk (and, in delete
//! mode, chown) another user's inbox. That is why
//! the mode is fixed in the same step, which needs `CAP_FOWNER`.
//!
//! The inbox itself is handled by path (`AT_FDCWD`); the inbox base is not
//! writable by users, so that name is fixed.
//!
//! Modes set (only on entries the walk took over):
//!
//! | Entry | Publish | Delete |
//! |-------|---------|--------|
//! | directory | `0700` | `0700` |
//! | regular file | [`FILE_MODE`] (`0600`) | unchanged (unlink needs only the directory) |
//! | symlink | unchanged (modes of links are meaningless) | unchanged |
//!
//! `0600` also stops the user writing a file they had left group/other
//! writable, and lets the job read a file they made `0000`.
//!
//! Publish (strict; any finding fails the job with its code):
//!
//! | Entry | Result |
//! |-------|--------|
//! | owned by the inbox owner or the service account | chowned to the service account |
//! | owned by anyone else | `foreign_owner` (a planted or hard-linked file of another user) |
//! | non-directory with more than one link | `hard_link` (chowning it would take over a file outside the inbox) |
//! | FIFO, socket, device | `special_file` |
//! | name not UTF-8, or with a control character | `invalid_file_name` |
//!
//! Delete (lenient; it must always be able to remove the inbox): every
//! directory is chowned (a directory cannot be hard-linked, and the
//! descriptor walk cannot be redirected, so it is inside the inbox); other
//! entries are chowned only when the publish rules would allow it and are
//! otherwise left alone, because removing them only needs write access to
//! their (now service-owned) directory.
//!
//! Entries already owned by the service account pass (their mode is still
//! fixed), so a rerun after an interrupted pod continues where the last run
//! stopped.
//!
//! # Limits
//!
//! - Open descriptors grow with the **depth** of the tree (each directory
//!   with children still to visit stays open). A tree deeper than the
//!   descriptor limit (typically 1024) fails with `ownership_failed`; the
//!   path-based tools that follow (transfer, `remove_dir_all`) have similar
//!   limits from `PATH_MAX`.
//! - A file descriptor the user opened for writing **before** the take-over
//!   survives it; the copy of such a file can be torn while its checksum
//!   verifies (accepted risk, see `docs/security-considerations.md`,
//!   *Accepted Risks* 1a).
//! - Only the classic mode bits are fixed. On POSIX ACLs, `chmod 0700` sets
//!   the mask to `---`, which disables every named user/group entry; other
//!   ACL models (NFSv4) are not handled.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{FchmodatFlags, FileStat, Mode, SFlag, fchmodat, fstat, fstatat};
use nix::unistd::{Gid, Uid, fchownat};
use serde::{Deserialize, Serialize};

/// Which job the inbox is taken over for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipMode {
    /// Strict: anything suspicious fails the publish.
    Publish,
    /// Lenient: only what removal needs; never fails on content.
    Delete,
}

impl OwnershipMode {
    /// The mode for a `JOB_TYPE` value (`publish_inbox` / `delete_inbox`).
    pub fn for_job_type(job_type: &str) -> Option<Self> {
        match job_type {
            "publish_inbox" => Some(Self::Publish),
            "delete_inbox" => Some(Self::Delete),
            _ => None,
        }
    }
}

/// Inputs of [`take_ownership`].
#[derive(Debug, Clone, Copy)]
pub struct OwnershipSpec {
    /// The inbox owner's uid (`InboxDB.owner.uid`).
    pub owner_uid: u32,
    /// The ids the inbox is handed to (`CITADEL_SERVICE_UID`/`_GID`).
    pub service_uid: u32,
    pub service_gid: u32,
    pub mode: OwnershipMode,
}

/// Counts from a successful walk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipSummary {
    /// Entries visited, the inbox itself included.
    pub entries: u64,
    /// Entries whose owner was changed (the rest were already the service's).
    pub changed: u64,
    /// Entries a delete left alone (foreign, hard-linked or special).
    pub skipped: u64,
}

/// Error code: an entry owned by someone other than the owner or service.
pub const FOREIGN_OWNER_CODE: &str = "foreign_owner";
/// Error code: a non-directory with more than one hard link.
pub const HARD_LINK_CODE: &str = "hard_link";
/// Error code: a FIFO, socket or device file.
pub const SPECIAL_FILE_CODE: &str = "special_file";
/// Error code: a name that is not UTF-8 or contains a control character.
pub const INVALID_FILE_NAME_CODE: &str = "invalid_file_name";
/// Error code: the inbox path is not a directory.
pub const NOT_A_DIRECTORY_CODE: &str = "inbox_not_a_directory";
/// Error code: an I/O error during the walk (e.g. missing `CAP_CHOWN` or
/// `CAP_FOWNER`).
pub const OWNERSHIP_FAILED_CODE: &str = "ownership_failed";
/// Error code: the main container found no usable report from the init
/// container.
pub const OWNERSHIP_NOT_TAKEN_CODE: &str = "ownership_not_taken";

/// Every code above. Citadel forwards these to Barbican as the inbox's
/// failure code, so the user learns why their publish failed.
pub const OWNERSHIP_FAILURE_CODES: [&str; 7] = [
    FOREIGN_OWNER_CODE,
    HARD_LINK_CODE,
    SPECIAL_FILE_CODE,
    INVALID_FILE_NAME_CODE,
    NOT_A_DIRECTORY_CODE,
    OWNERSHIP_FAILED_CODE,
    OWNERSHIP_NOT_TAKEN_CODE,
];

/// Why the inbox could not be taken over.
#[derive(Debug, thiserror::Error)]
pub enum OwnershipError {
    #[error("{path:?} is owned by uid {uid}, not by the inbox owner")]
    ForeignOwner { path: PathBuf, uid: u32 },
    #[error("{path:?} has {links} hard links")]
    HardLink { path: PathBuf, links: u64 },
    #[error("{path:?} is a FIFO, socket or device file")]
    SpecialFile { path: PathBuf },
    #[error("{path:?}: file names must be UTF-8 without control characters")]
    InvalidFileName { path: PathBuf },
    #[error("{path:?} is not a directory")]
    NotADirectory { path: PathBuf },
    #[error("{path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl OwnershipError {
    /// Stable error code (one of [`OWNERSHIP_FAILURE_CODES`]).
    pub fn code(&self) -> &'static str {
        match self {
            Self::ForeignOwner { .. } => FOREIGN_OWNER_CODE,
            Self::HardLink { .. } => HARD_LINK_CODE,
            Self::SpecialFile { .. } => SPECIAL_FILE_CODE,
            Self::InvalidFileName { .. } => INVALID_FILE_NAME_CODE,
            Self::NotADirectory { .. } => NOT_A_DIRECTORY_CODE,
            Self::Io { .. } => OWNERSHIP_FAILED_CODE,
        }
    }

    /// True for findings about the inbox content (a security event), as
    /// opposed to an I/O failure.
    pub fn is_security_event(&self) -> bool {
        matches!(
            self,
            Self::ForeignOwner { .. } | Self::HardLink { .. } | Self::SpecialFile { .. }
        )
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> OwnershipError + '_ {
    move |source| OwnershipError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn errno_err(path: &Path) -> impl FnOnce(Errno) -> OwnershipError + '_ {
    move |e| io_err(path)(io::Error::from(e))
}

/// Mode every taken-over directory gets: no group/other bits, no
/// setuid/setgid/sticky.
pub const DIR_MODE: u32 = 0o700;
/// Mode every taken-over regular file gets in a publish.
pub const FILE_MODE: u32 = 0o600;

/// Flags for opening a directory of the walk (to list it): never through a
/// symlink.
fn dir_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

/// The kind of an entry, from `st_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
    Symlink,
    /// FIFO, socket, block or character device.
    Special,
}

/// The parts of a `stat` the walk rules use.
#[derive(Debug, Clone, Copy)]
struct Entry {
    kind: Kind,
    uid: u32,
    gid: u32,
    nlink: u64,
    /// Permission bits including setuid/setgid/sticky (`st_mode & 0o7777`).
    perm: u32,
    dev: u64,
    ino: u64,
}

impl From<&FileStat> for Entry {
    fn from(st: &FileStat) -> Self {
        let fmt = SFlag::from_bits_truncate(st.st_mode & SFlag::S_IFMT.bits());
        let kind = if fmt == SFlag::S_IFDIR {
            Kind::Dir
        } else if fmt == SFlag::S_IFREG {
            Kind::File
        } else if fmt == SFlag::S_IFLNK {
            Kind::Symlink
        } else {
            Kind::Special
        };
        // The casts widen platform-dependent integer types (nlink_t, dev_t).
        #[allow(clippy::unnecessary_cast)]
        Self {
            kind,
            uid: st.st_uid,
            gid: st.st_gid,
            nlink: st.st_nlink as u64,
            perm: (st.st_mode as u32) & 0o7777,
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
        }
    }
}

/// What to do with one entry.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Chown,
    AlreadyOwned,
    Skip,
}

/// Apply the walk rules (module docs) to one entry.
fn judge(path: &Path, entry: &Entry, spec: &OwnershipSpec) -> Result<Verdict, OwnershipError> {
    let publish = spec.mode == OwnershipMode::Publish;
    let reject_or_skip = |e: OwnershipError| if publish { Err(e) } else { Ok(Verdict::Skip) };

    let already = entry.uid == spec.service_uid && entry.gid == spec.service_gid;
    let owner_ok = entry.uid == spec.owner_uid || entry.uid == spec.service_uid;
    let chown_or_already = if already {
        Verdict::AlreadyOwned
    } else {
        Verdict::Chown
    };

    match entry.kind {
        Kind::Dir => {
            if !owner_ok && publish {
                return Err(OwnershipError::ForeignOwner {
                    path: path.to_path_buf(),
                    uid: entry.uid,
                });
            }
            Ok(chown_or_already)
        }
        Kind::Special => reject_or_skip(OwnershipError::SpecialFile {
            path: path.to_path_buf(),
        }),
        Kind::File | Kind::Symlink => {
            if !owner_ok {
                return reject_or_skip(OwnershipError::ForeignOwner {
                    path: path.to_path_buf(),
                    uid: entry.uid,
                });
            }
            if entry.nlink > 1 {
                return reject_or_skip(OwnershipError::HardLink {
                    path: path.to_path_buf(),
                    links: entry.nlink,
                });
            }
            Ok(chown_or_already)
        }
    }
}

/// A sub-directory found in a listing, still to be taken over and listed.
/// It holds its parent open: the parent is already service-owned and
/// `0700`, so `name` in it cannot change any more.
struct PendingDir {
    parent: Rc<Dir>,
    name: CString,
    path: PathBuf,
    /// What the listing saw (`fstatat`); the opened directory must have
    /// the same `(dev, ino)`.
    entry: Entry,
}

/// Make the inbox at `inbox` owned by the service account (module docs).
///
/// A missing inbox is a success with nothing visited: a rerun after the
/// inbox was already removed, or a delete of an inbox that was never
/// created. Blocking; call it from a blocking context.
pub fn take_ownership(
    inbox: &Path,
    spec: &OwnershipSpec,
) -> Result<OwnershipSummary, OwnershipError> {
    let mut summary = OwnershipSummary::default();
    // The inbox base is not writable by users, so the inbox's own name is
    // fixed and may be used like an entry of a frozen directory.
    let name = CString::new(inbox.as_os_str().as_bytes()).map_err(|e| OwnershipError::Io {
        path: inbox.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, e),
    })?;
    let entry = match fstatat(None, name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => Entry::from(&st),
        Err(Errno::ENOENT) => return Ok(summary),
        Err(e) => return Err(errno_err(inbox)(e)),
    };
    if entry.kind != Kind::Dir {
        return Err(OwnershipError::NotADirectory {
            path: inbox.to_path_buf(),
        });
    }

    // Depth-first. Open descriptors: the directories that still have
    // children on the stack, i.e. about the current depth.
    let mut pending = Vec::new();
    take_dir(None, &name, inbox, &entry, spec, &mut summary, &mut pending)?;
    while let Some(dir) = pending.pop() {
        take_dir(
            Some(dir.parent.as_raw_fd()),
            &dir.name,
            &dir.path,
            &dir.entry,
            spec,
            &mut summary,
            &mut pending,
        )?;
    }
    Ok(summary)
}

/// Take over the directory `name` in `parent` (judge, `fchownat`,
/// `fchmodat 0700`), then open and list it: leaves are handled at once,
/// sub-directories are queued.
///
/// `parent` is frozen already (or, for the inbox itself, `None` and `name`
/// is the inbox path in the non-user-writable base), so `name` cannot be
/// swapped and the `*at` calls act on the directory `entry` describes. The
/// opened descriptor is still checked against `entry`'s `(dev, ino)`.
///
/// The order matters: once the directory is service-owned **and** `0700`,
/// the user can neither change its mode back nor add, remove or rename
/// entries in it, so the names listed afterwards stay put. A chown alone is
/// not enough: it keeps group/other write bits.
/// Changing the mode before opening also lets the walk enter a directory
/// the user made `0000` without relying on `CAP_DAC_READ_SEARCH`.
fn take_dir(
    parent: Option<RawFd>,
    name: &CStr,
    path: &Path,
    entry: &Entry,
    spec: &OwnershipSpec,
    summary: &mut OwnershipSummary,
    pending: &mut Vec<PendingDir>,
) -> Result<(), OwnershipError> {
    summary.entries += 1;
    match judge(path, entry, spec)? {
        Verdict::Chown => {
            fchownat(
                parent,
                name,
                Some(Uid::from_raw(spec.service_uid)),
                Some(Gid::from_raw(spec.service_gid)),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            )
            .map_err(errno_err(path))?;
            summary.changed += 1;
        }
        Verdict::AlreadyOwned => {}
        Verdict::Skip => unreachable!("directories are never skipped"),
    }
    if entry.perm != DIR_MODE {
        // Needs CAP_FOWNER: the directory now belongs to the service
        // account. NoFollowSymlink: fails rather than follows if the name
        // were a symlink after all.
        fchmodat(
            parent,
            name,
            Mode::from_bits_truncate(DIR_MODE),
            FchmodatFlags::NoFollowSymlink,
        )
        .map_err(errno_err(path))?;
    }

    let fd =
        nix::fcntl::openat(parent, name, dir_flags(), Mode::empty()).map_err(errno_err(path))?;
    // SAFETY: `openat` just returned this descriptor and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let opened = Entry::from(&fstat(fd.as_raw_fd()).map_err(errno_err(path))?);
    if (opened.dev, opened.ino) != (entry.dev, entry.ino) {
        // Cannot happen while the parent is frozen; refuse rather than list
        // a directory that was not judged.
        return Err(OwnershipError::Io {
            path: path.to_path_buf(),
            source: io::Error::other("directory changed during the take-over"),
        });
    }

    let mut dir = Dir::from(fd).map_err(errno_err(path))?;
    let dir_fd = dir.as_raw_fd();
    let mut subdirs = Vec::new();
    for item in dir.iter() {
        let item = item.map_err(errno_err(path))?;
        let name = item.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let child = path.join(OsStr::from_bytes(name.to_bytes()));
        // A publish reports, logs and catalogs names as strings: a non-UTF-8
        // name would be mangled (two names collapsing into one) and a control
        // character could forge log lines. A delete takes anything.
        if spec.mode == OwnershipMode::Publish
            && std::str::from_utf8(name.to_bytes())
                .map_or(true, |n| n.chars().any(char::is_control))
        {
            return Err(OwnershipError::InvalidFileName { path: child });
        }
        let st =
            fstatat(Some(dir_fd), name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(errno_err(&child))?;
        let entry = Entry::from(&st);
        if entry.kind == Kind::Dir {
            subdirs.push((name.to_owned(), child, entry));
        } else {
            take_leaf(dir_fd, name, &child, &entry, spec, summary)?;
        }
    }
    let parent = Rc::new(dir);
    pending.extend(subdirs.into_iter().map(|(name, path, entry)| PendingDir {
        parent: Rc::clone(&parent),
        name,
        path,
        entry,
    }));
    Ok(())
}

/// Judge and take over one non-directory `name` in the (already frozen)
/// directory `dir_fd`. Symlinks are changed themselves, never followed. A
/// publish also makes regular files `0600`, so a file the user left
/// group/other-writable cannot be rewritten after the take-over, and one
/// they made unreadable (`0000`) can still be copied.
fn take_leaf(
    dir_fd: RawFd,
    name: &CStr,
    path: &Path,
    entry: &Entry,
    spec: &OwnershipSpec,
    summary: &mut OwnershipSummary,
) -> Result<(), OwnershipError> {
    summary.entries += 1;
    match judge(path, entry, spec)? {
        Verdict::Skip => {
            summary.skipped += 1;
            return Ok(());
        }
        Verdict::Chown => {
            fchownat(
                Some(dir_fd),
                name,
                Some(Uid::from_raw(spec.service_uid)),
                Some(Gid::from_raw(spec.service_gid)),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            )
            .map_err(errno_err(path))?;
            summary.changed += 1;
        }
        Verdict::AlreadyOwned => {}
    }
    if spec.mode == OwnershipMode::Publish && entry.kind == Kind::File && entry.perm != FILE_MODE {
        // NoFollowSymlink: the name was just seen as a regular file and its
        // directory is frozen; should it be a symlink anyway, this fails
        // (EOPNOTSUPP) instead of changing the link's target.
        fchmodat(
            Some(dir_fd),
            name,
            Mode::from_bits_truncate(FILE_MODE),
            FchmodatFlags::NoFollowSymlink,
        )
        .map_err(errno_err(path))?;
    }
    Ok(())
}

/// In the main container, after the init container reported success:
/// confirm the inbox (if it still exists) is a directory owned by the
/// service account. A cheap guard against a report that does not belong
/// to this inbox; the init container has already fixed every mode.
pub fn check_taken_over(inbox: &Path, service_uid: u32) -> io::Result<()> {
    let top = match std::fs::symlink_metadata(inbox) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !top.is_dir() || top.uid() != service_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{inbox:?} is not a directory owned by uid {service_uid}"),
        ));
    }
    Ok(())
}

/// What the init container tells the main container (a JSON file in the
/// shared `emptyDir`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipReport {
    /// The walk succeeded; the job may continue.
    pub ok: bool,
    /// Error code when `ok` is false (one of [`OWNERSHIP_FAILURE_CODES`]).
    #[serde(default)]
    pub code: Option<String>,
    /// Human-readable detail when `ok` is false.
    #[serde(default)]
    pub message: Option<String>,
    /// Counts of a successful walk.
    #[serde(default)]
    pub summary: OwnershipSummary,
}

impl OwnershipReport {
    /// The report for a walk result.
    pub fn from_result(result: &Result<OwnershipSummary, OwnershipError>) -> Self {
        match result {
            Ok(summary) => Self {
                ok: true,
                code: None,
                message: None,
                summary: *summary,
            },
            Err(e) => Self {
                ok: false,
                code: Some(e.code().to_string()),
                message: Some(e.to_string()),
                summary: OwnershipSummary::default(),
            },
        }
    }
}

/// Default location of the report in both containers.
pub const DEFAULT_REPORT_PATH: &str = "/run/citadel/ownership.json";

/// Write `report` to `path` (mode `0644`, so the main container can read a
/// report written by uid 0). Written to a temporary name and renamed, so a
/// reader never sees half a report.
pub fn write_report(path: &Path, report: &OwnershipReport) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec(report).map_err(io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&tmp, path)
}

/// Read the report at `path`. A missing or malformed report is an error:
/// the main container must not continue without proof that the inbox is
/// the service account's.
pub fn read_report(path: &Path) -> Result<OwnershipReport, String> {
    let body = std::fs::read(path).map_err(|e| format!("cannot read {path:?}: {e}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("malformed {path:?}: {e}"))
}
