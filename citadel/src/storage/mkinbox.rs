//! `citadel-mkinbox`: give a new inbox directory to its user (DESIGN_GOALS
//! F11, Citadel architecture decision 24).
//!
//! Citadel runs as its unprivileged service account. It creates
//! `{inbox_base}/{id}` itself (mode `0700`), then runs this small helper,
//! installed **setuid root**, to chown that one directory to the inbox
//! owner:
//!
//! ```text
//! citadel-mkinbox <inbox-id-hex> <uid> <gid>
//! ```
//!
//! A compromised Citadel can run the helper with any arguments, so the
//! helper trusts nothing from its caller:
//!
//! - **Base path from a root-owned file**, [`CONFIG_PATH`], never from
//!   arguments or the environment (the helper reads no environment at
//!   all). The file must be owned by root and not writable by group or
//!   others. Otherwise Citadel could hand users directories elsewhere, e.g.
//!   in the protected warehouse.
//! - **Strict arguments**: the id is exactly 24 lowercase hex characters (one
//!   path segment, no `/`, no `..`); uid and gid are numbers in the
//!   configured `min_id`..=`max_id` range and not reserved (`common::ids`:
//!   `nobody`, `(uid_t)-1`, which `fchownat` treats as "unchanged").
//! - **Only the service account may use it**: the caller's real uid must
//!   own the inbox base directory.
//! - **The opened entry is checked, not the name**: the inbox is opened with
//!   `O_PATH | O_NOFOLLOW`, then `fstat` must show a directory owned by the
//!   caller (a new inbox) or already by the target (a retry), and the chown
//!   uses that descriptor (`fchownat(fd, "", AT_EMPTY_PATH)`). A swapped-in
//!   symlink is not followed, and a directory cannot be a hard link to
//!   anything outside.
//! - **Least privilege**: `O_PATH` needs only search permission, so the
//!   helper needs no `DAC_*` capability; the Citadel pod keeps only `CHOWN`
//!   in its bounding set for it.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The helper's configuration file. Fixed at compile time on purpose: see
/// the module docs.
pub const CONFIG_PATH: &str = "/etc/citadel/mkinbox.conf";

/// Exit codes (also used to map failures to messages in Citadel).
pub mod exit {
    /// Done (or already done).
    pub const OK: i32 = 0;
    /// Bad arguments.
    pub const USAGE: i32 = 2;
    /// Missing, untrusted or malformed configuration file.
    pub const CONFIG: i32 = 3;
    /// Refused: the caller does not own the base, or the entry is not a
    /// directory owned by the caller or the target.
    pub const REFUSED: i32 = 4;
    /// I/O error (e.g. the inbox does not exist, chown not permitted).
    pub const IO: i32 = 5;
}

/// Contents of [`CONFIG_PATH`]: `key = value` lines, `#` comments.
///
/// ```text
/// inbox_base = /srv/inboxes
/// min_id = 1000
/// max_id = 65533
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkinboxConfig {
    /// Absolute path of the inbox base directory (`CITADEL_INBOX_BASE_PATH`).
    pub inbox_base: PathBuf,
    /// Lowest uid/gid the helper hands a directory to (default 1000).
    pub min_id: u32,
    /// Highest uid/gid the helper hands a directory to (default 65533). The
    /// reserved ids (`common::ids::RESERVED_IDS`, including `(uid_t)-1`,
    /// which `fchownat` would treat as "unchanged") are refused regardless.
    pub max_id: u32,
}

impl MkinboxConfig {
    /// The accepted ids.
    pub fn ids(&self) -> common::ids::IdRange {
        common::ids::IdRange {
            min: self.min_id,
            max: self.max_id,
        }
    }
}

/// Why the helper refused or failed. `exit_code` gives the process status.
#[derive(Debug, thiserror::Error)]
pub enum MkinboxError {
    #[error("usage: citadel-mkinbox <inbox-id-hex> <uid> <gid>: {0}")]
    Usage(String),
    #[error("configuration {path}: {reason}")]
    Config { path: String, reason: String },
    #[error("refused: {0}")]
    Refused(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

impl MkinboxError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => exit::USAGE,
            Self::Config { .. } => exit::CONFIG,
            Self::Refused(_) => exit::REFUSED,
            Self::Io { .. } => exit::IO,
        }
    }
}

fn config_err(path: &Path, reason: impl Into<String>) -> MkinboxError {
    MkinboxError::Config {
        path: path.display().to_string(),
        reason: reason.into(),
    }
}

/// Parse the configuration text.
pub fn parse_config(path: &Path, text: &str) -> Result<MkinboxConfig, MkinboxError> {
    let mut inbox_base = None;
    let mut min_id = common::ids::DEFAULT_MIN_ID;
    let mut max_id = common::ids::DEFAULT_MAX_ID;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| config_err(path, format!("not 'key = value': {line:?}")))?;
        match (key.trim(), value.trim()) {
            ("inbox_base", v) => {
                let p = PathBuf::from(v);
                if !p.is_absolute() {
                    return Err(config_err(path, "inbox_base must be absolute"));
                }
                inbox_base = Some(p);
            }
            ("min_id", v) => {
                min_id = v
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| config_err(path, "min_id must be a positive number"))?;
            }
            ("max_id", v) => {
                max_id = v
                    .parse::<u32>()
                    .map_err(|_| config_err(path, "max_id must be a number"))?;
            }
            (k, _) => return Err(config_err(path, format!("unknown key {k:?}"))),
        }
    }
    common::ids::IdRange::new(min_id, max_id).map_err(|e| config_err(path, e))?;
    Ok(MkinboxConfig {
        inbox_base: inbox_base.ok_or_else(|| config_err(path, "inbox_base is missing"))?,
        min_id,
        max_id,
    })
}

/// Read and parse the configuration at `path`, which must be a regular file
/// owned by `trusted_uid` (root in production), not writable by group or
/// others and not a symlink, in directories owned by root or `trusted_uid`
/// that only their owner can write (sticky directories excepted).
pub fn load_config(path: &Path, trusted_uid: u32) -> Result<MkinboxConfig, MkinboxError> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let trusted = |m: &std::fs::Metadata| m.uid() == trusted_uid || m.uid() == 0;

    // Every directory above the file must be trusted too, or whoever can
    // write one could swap the file. World-writable only with the sticky bit
    // (like /tmp), as OpenSSH's safe-path check.
    let parent = path
        .parent()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .ok_or_else(|| config_err(path, "cannot resolve its directory"))?;
    for dir in parent.ancestors() {
        let meta = std::fs::symlink_metadata(dir).map_err(|e| config_err(path, e.to_string()))?;
        if !trusted(&meta) || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0) {
            return Err(config_err(
                path,
                format!("directory {dir:?} is not root-owned or is writable by others"),
            ));
        }
    }

    // Check and read the same open file (no stat-then-open window); never
    // through a symlink.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(parent.join(path.file_name().unwrap_or_default()))
        .map_err(|e| config_err(path, e.to_string()))?;
    let meta = file
        .metadata()
        .map_err(|e| config_err(path, e.to_string()))?;
    if !meta.is_file() {
        return Err(config_err(path, "not a regular file"));
    }
    if meta.uid() != trusted_uid {
        return Err(config_err(
            path,
            format!("owned by uid {}, must be {trusted_uid}", meta.uid()),
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(config_err(path, "writable by group or others"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| config_err(path, e.to_string()))?;
    parse_config(path, &text)
}

/// Validated arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkinboxArgs {
    /// The inbox id: exactly 24 lowercase hex characters.
    pub inbox_id: String,
    pub uid: u32,
    pub gid: u32,
}

/// Validate `args` (without the program name) against the accepted `ids`.
pub fn parse_args(args: &[String], ids: common::ids::IdRange) -> Result<MkinboxArgs, MkinboxError> {
    let [id, uid, gid] = args else {
        return Err(MkinboxError::Usage(format!(
            "expected 3 arguments, got {}",
            args.len()
        )));
    };
    if id.len() != 24
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(MkinboxError::Usage(format!(
            "inbox id must be 24 lowercase hex characters, got {id:?}"
        )));
    }
    let number = |name: &str, raw: &str| -> Result<u32, MkinboxError> {
        let n = raw
            .parse::<u32>()
            .map_err(|_| MkinboxError::Usage(format!("{name} must be a number, got {raw:?}")))?;
        ids.check(n)
            .map_err(|e| MkinboxError::Usage(format!("{name}: {e}")))?;
        Ok(n)
    };
    Ok(MkinboxArgs {
        inbox_id: id.clone(),
        uid: number("uid", uid)?,
        gid: number("gid", gid)?,
    })
}

fn cstring(path: &Path) -> Result<CString, MkinboxError> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| MkinboxError::Refused(format!("{path:?} contains NUL")))
}

fn io_err(context: impl Into<String>) -> impl FnOnce(io::Error) -> MkinboxError {
    let context = context.into();
    move |source| MkinboxError::Io { context, source }
}

/// `openat(dirfd, path, O_PATH | O_NOFOLLOW | O_CLOEXEC | extra)`.
fn open_path(dirfd: Option<&OwnedFd>, path: &CString, extra: i32) -> io::Result<OwnedFd> {
    let dirfd = dirfd.map_or(nix::libc::AT_FDCWD, |fd| fd.as_raw_fd());
    // SAFETY: `path` is a valid NUL-terminated string; the returned fd (if
    // non-negative) is owned by nobody else.
    let fd = unsafe {
        nix::libc::openat(
            dirfd,
            path.as_ptr(),
            nix::libc::O_PATH | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC | extra,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh, valid descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `fstat(fd)`.
fn fstat(fd: &OwnedFd) -> io::Result<nix::libc::stat> {
    let mut st = std::mem::MaybeUninit::<nix::libc::stat>::uninit();
    // SAFETY: `st` points to writable memory of the right size.
    if unsafe { nix::libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstat succeeded, so `st` is initialised.
    Ok(unsafe { st.assume_init() })
}

fn is_dir(st: &nix::libc::stat) -> bool {
    st.st_mode & nix::libc::S_IFMT == nix::libc::S_IFDIR
}

/// Chown `{base}/{inbox_id}` to `uid:gid` (module docs). `caller_uid` is the
/// process's real uid. Idempotent: an inbox already owned by `uid:gid`
/// succeeds without change.
pub fn chown_inbox(base: &Path, args: &MkinboxArgs, caller_uid: u32) -> Result<(), MkinboxError> {
    let base_fd = open_path(None, &cstring(base)?, nix::libc::O_DIRECTORY)
        .map_err(io_err(format!("cannot open inbox base {base:?}")))?;
    let base_st = fstat(&base_fd).map_err(io_err("cannot stat inbox base"))?;
    if !is_dir(&base_st) {
        return Err(MkinboxError::Refused(format!(
            "{base:?} is not a directory"
        )));
    }
    if base_st.st_uid != caller_uid {
        return Err(MkinboxError::Refused(format!(
            "caller uid {caller_uid} does not own the inbox base (owner uid {})",
            base_st.st_uid
        )));
    }

    let name = cstring(Path::new(&args.inbox_id))?;
    let fd = open_path(Some(&base_fd), &name, 0)
        .map_err(io_err(format!("cannot open inbox {}", args.inbox_id)))?;
    let st = fstat(&fd).map_err(io_err("cannot stat inbox"))?;
    if !is_dir(&st) {
        return Err(MkinboxError::Refused(format!(
            "inbox {} is not a directory",
            args.inbox_id
        )));
    }
    if st.st_uid == args.uid && st.st_gid == args.gid {
        return Ok(()); // A retry: already done.
    }
    if st.st_uid != caller_uid {
        return Err(MkinboxError::Refused(format!(
            "inbox {} is owned by uid {}, neither the caller nor the target",
            args.inbox_id, st.st_uid
        )));
    }
    let empty = CString::default();
    // SAFETY: `fd` is a valid O_PATH descriptor and `empty` a valid C string.
    let rc = unsafe {
        nix::libc::fchownat(
            fd.as_raw_fd(),
            empty.as_ptr(),
            args.uid,
            args.gid,
            nix::libc::AT_EMPTY_PATH,
        )
    };
    if rc != 0 {
        return Err(io_err(format!("cannot chown inbox {}", args.inbox_id))(
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

/// The whole helper: configuration from `config_path` (trusted owner
/// `trusted_uid`), then arguments, then the chown.
pub fn run(
    config_path: &Path,
    trusted_uid: u32,
    args: &[String],
    caller_uid: u32,
) -> Result<(), MkinboxError> {
    let config = load_config(config_path, trusted_uid)?;
    let args = parse_args(args, config.ids())?;
    chown_inbox(&config.inbox_base, &args, caller_uid)
}

/// Startup check in Citadel (production, ownership enforced): the helper
/// at `helper` is a root-owned setuid file, and the helper's configuration
/// names `inbox_base`. Catches a missing helper, a lost setuid bit (e.g. an
/// image built without it) or a config for another path at deploy time.
pub fn check_installation(
    helper: &Path,
    config_path: &Path,
    inbox_base: &Path,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(helper).map_err(|e| format!("{helper:?}: {e}"))?;
    if meta.uid() != 0 || meta.mode() & 0o4000 == 0 {
        return Err(format!(
            "{helper:?} must be owned by root with the setuid bit (found uid {}, mode {:o})",
            meta.uid(),
            meta.mode() & 0o7777
        ));
    }
    let config = load_config(config_path, 0).map_err(|e| e.to_string())?;
    if config.inbox_base != inbox_base {
        return Err(format!(
            "{config_path:?} has inbox_base {:?}, but CITADEL_INBOX_BASE_PATH is {inbox_base:?}",
            config.inbox_base
        ));
    }
    Ok(())
}
