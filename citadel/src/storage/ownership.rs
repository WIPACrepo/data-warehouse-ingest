//! Taking ownership of an inbox before a publish or delete (DESIGN_GOALS
//! F11, Citadel architecture decision 23).
//!
//! While an inbox is open, its owner (the user) owns the files they upload.
//! When a publish or delete starts, the job first makes the whole inbox tree
//! owned by Citadel's service account. From then on the user cannot change
//! anything in it, so the publish copies exactly what the scan approved.
//!
//! # Who runs what
//!
//! - [`take_ownership`] runs in the job pod's **init container** (`citadel-job
//!   take-ownership`), as uid 0 with only `CAP_CHOWN` and
//!   `CAP_DAC_READ_SEARCH`. It always exits 0 and writes an
//!   [`OwnershipReport`] to a shared `emptyDir`.
//! - The **main container** (service uid, no capabilities) reads the report
//!   ([`read_report`]), then [`normalize_modes`]: as the new owner it can
//!   make every directory `0700` and (publish) every file `0600`, which also
//!   repairs files the user made unreadable.
//!
//! # Walk rules
//!
//! The walk is top-down and **chowns each directory before it lists it**.
//! Once a directory belongs to the service account the user can no longer
//! add, remove or rename entries in it, so every name the walk reads stays
//! put: path-based calls are race-free here. (The inbox base directory is
//! not writable by users, so the inbox's own name is fixed too.) Nothing is
//! followed: `lchown` changes symlinks themselves.
//!
//! Publish (strict; any finding fails the job with its code):
//!
//! | Entry | Result |
//! |-------|--------|
//! | owned by the inbox owner or the service account | chowned to the service account |
//! | owned by anyone else | `foreign_owner` (a planted or hard-linked file of another user) |
//! | non-directory with more than one link | `hard_link` (chowning it would take over a file outside the inbox) |
//! | FIFO, socket, device | `special_file` |
//!
//! Delete (lenient; it must always be able to remove the inbox): every
//! directory is chowned (a directory cannot be hard-linked, so it is inside
//! the inbox); other entries are chowned only when the publish rules would
//! allow it and are otherwise left alone, because removing them only needs
//! write access to their (now service-owned) directory.
//!
//! Entries already owned by the service account pass, so a rerun after an
//! interrupted pod continues where the last run stopped.

use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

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
/// Error code: the inbox path is not a directory.
pub const NOT_A_DIRECTORY_CODE: &str = "inbox_not_a_directory";
/// Error code: an I/O error during the walk (e.g. missing `CAP_CHOWN`).
pub const OWNERSHIP_FAILED_CODE: &str = "ownership_failed";
/// Error code: the main container found no usable report from the init
/// container.
pub const OWNERSHIP_NOT_TAKEN_CODE: &str = "ownership_not_taken";

/// Every code above. Citadel forwards these to Barbican as the inbox's
/// failure code, so the user learns why their publish failed.
pub const OWNERSHIP_FAILURE_CODES: [&str; 6] = [
    FOREIGN_OWNER_CODE,
    HARD_LINK_CODE,
    SPECIAL_FILE_CODE,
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

/// What to do with one entry.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Chown,
    AlreadyOwned,
    Skip,
}

/// Apply the walk rules (module docs) to one entry.
fn judge(
    path: &Path,
    meta: &std::fs::Metadata,
    spec: &OwnershipSpec,
) -> Result<Verdict, OwnershipError> {
    use std::os::unix::fs::FileTypeExt;
    let ft = meta.file_type();
    let publish = spec.mode == OwnershipMode::Publish;
    let reject_or_skip = |e: OwnershipError| if publish { Err(e) } else { Ok(Verdict::Skip) };

    let already = meta.uid() == spec.service_uid && meta.gid() == spec.service_gid;
    let owner_ok = meta.uid() == spec.owner_uid || meta.uid() == spec.service_uid;

    if ft.is_dir() {
        if !owner_ok && publish {
            return Err(OwnershipError::ForeignOwner {
                path: path.to_path_buf(),
                uid: meta.uid(),
            });
        }
        return Ok(if already {
            Verdict::AlreadyOwned
        } else {
            Verdict::Chown
        });
    }
    if ft.is_fifo() || ft.is_socket() || ft.is_block_device() || ft.is_char_device() {
        return reject_or_skip(OwnershipError::SpecialFile {
            path: path.to_path_buf(),
        });
    }
    if !owner_ok {
        return reject_or_skip(OwnershipError::ForeignOwner {
            path: path.to_path_buf(),
            uid: meta.uid(),
        });
    }
    if meta.nlink() > 1 {
        return reject_or_skip(OwnershipError::HardLink {
            path: path.to_path_buf(),
            links: meta.nlink(),
        });
    }
    Ok(if already {
        Verdict::AlreadyOwned
    } else {
        Verdict::Chown
    })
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
    let top = match std::fs::symlink_metadata(inbox) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(summary),
        Err(e) => return Err(io_err(inbox)(e)),
    };
    if !top.file_type().is_dir() {
        return Err(OwnershipError::NotADirectory {
            path: inbox.to_path_buf(),
        });
    }

    // Directories still to list. Each is already service-owned when pushed.
    let mut pending = Vec::new();
    visit(inbox, &top, spec, &mut summary, &mut pending)?;

    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).map_err(io_err(&dir))? {
            let entry = entry.map_err(io_err(&dir))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).map_err(io_err(&path))?;
            visit(&path, &meta, spec, &mut summary, &mut pending)?;
        }
    }
    Ok(summary)
}

/// Judge and (if needed) chown one entry; queue directories for listing.
fn visit(
    path: &Path,
    meta: &std::fs::Metadata,
    spec: &OwnershipSpec,
    summary: &mut OwnershipSummary,
    pending: &mut Vec<PathBuf>,
) -> Result<(), OwnershipError> {
    summary.entries += 1;
    match judge(path, meta, spec)? {
        Verdict::Skip => {
            summary.skipped += 1;
            return Ok(());
        }
        Verdict::Chown => {
            std::os::unix::fs::lchown(path, Some(spec.service_uid), Some(spec.service_gid))
                .map_err(io_err(path))?;
            summary.changed += 1;
        }
        Verdict::AlreadyOwned => {}
    }
    if meta.file_type().is_dir() {
        pending.push(path.to_path_buf());
    }
    Ok(())
}

/// After [`take_ownership`], run as the service account: make every
/// service-owned directory `0700` and, for a publish, every service-owned
/// regular file `0600`.
///
/// The user may have left modes that keep even the owner out (`0000`); the
/// new owner may change them without any capability. Directories are fixed
/// before they are listed. Entries owned by someone else (left by a delete)
/// and symlinks are not touched. A missing inbox is a success.
pub fn normalize_modes(inbox: &Path, mode: OwnershipMode, service_uid: u32) -> io::Result<()> {
    let set = |path: &Path, bits: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
    };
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
    set(inbox, 0o700)?;
    let mut pending = vec![inbox.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.uid() != service_uid {
                continue;
            }
            if meta.is_dir() {
                set(&path, 0o700)?;
                pending.push(path);
            } else if meta.is_file() && mode == OwnershipMode::Publish {
                set(&path, 0o600)?;
            }
        }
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
