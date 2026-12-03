//! citadel-job: Job executor for file transfers
//!
//! This binary runs as a Kubernetes Job or local process to execute
//! file transfer operations managed by the Citadel service.
//!
//! # Environment Variables
//!
//! Required:
//! - `JOB_ID` - Unique job identifier
//! - `JOB_TYPE` - Job type (publish_inbox, delete_inbox)
//! - `INBOX_ID` - MongoDB ObjectId of the inbox (24 hex chars; anything else is
//!   a startup error)
//! - `INBOX_PATH` - Filesystem path to the inbox directory
//! - `WAREHOUSE_PATH` - Publish destination, `{CITADEL_PROTECTED_BASE_PATH}/{warehouse_path}`
//!   (publish jobs only; delete jobs ignore it)
//!
//! Optional (with defaults):
//! - `CITADEL_CALLBACK_URL` - http://localhost:8081/api/v1/job/callback
//! - `CITADEL_JOB_KEY_FILE` - /etc/citadel/job-key/job-key: this job's own
//!   key, used to sign every callback and progress report
//!   (`citadel::jobs::job_key`, architecture decision 25)
//! - `CITADEL_TRANSFER_PARALLELISM` - 4
//! - `CITADEL_TRANSFER_CHUNK_SIZE_MB` - 16
//! - `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` - 30 (progress reports, which
//!   also carry Citadel's bail-out decision)
//! - `CITADEL_PROTECTED_BASE_PATH` - warehouse validation base (from CitadelConfig)
//! - `CITADEL_INBOX_*` - inbox security settings (see citadel/src/docs/configuration.md)
//!
//! Inbox ownership (DESIGN_GOALS F11):
//! - `CITADEL_INBOX_OWNERSHIP` - `enforce` (default) or `off` (testing mode only)
//! - `CITADEL_OWNERSHIP_REPORT` - /run/citadel/ownership.json
//! - `CITADEL_SERVICE_UID` / `CITADEL_SERVICE_GID` - 1000
//!
//! # `citadel-job take-ownership`
//!
//! Run as the job pod's init container (uid 0, `CAP_CHOWN` + `CAP_FOWNER` +
//! `CAP_DAC_READ_SEARCH`): makes the inbox at `INBOX_PATH` owned by the
//! service account with modes `0700`/`0600` (`citadel::storage::ownership`),
//! checking entries against
//! `INBOX_OWNER_UID`, and writes the verdict to `CITADEL_OWNERSHIP_REPORT`.
//! It exits 0 whatever the verdict (non-zero only if it cannot write the
//! report); the main run reads the report first and fails the job with its
//! code if the take-over failed.
//!
//! # Progress and bail-out (P4.1)
//!
//! While a publish transfer runs, every
//! `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` (first one interval after the
//! start) the current `ProgressTracker` snapshot is POSTed to Citadel's
//! `POST /api/v1/job/progress` (signed with the job key), which forwards it
//! to Barbican.
//! - **Bail-out**: the response says whether to stop (`stop: true` when
//!   Citadel confirmed the inbox is no longer `publishing`,
//!   `citadel::jobs::metadata_poll`). The transfer is
//!   then cancelled via a `CancellationToken`.
//! - The job has **no MongoDB access** (architecture decision 13): Citadel's
//!   HTTP API is its only coordination channel.
//! - Progress-report failures are logged + retried with bounded backoff and
//!   never fail the transfer; while Citadel is unreachable the job keeps
//!   transferring.

use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use citadel::config::InboxOwnership;
use citadel::handlers::job_progress::JobProgressResponse;
use citadel::jobs::types::WorkerFailure;
use citadel::storage::ownership::{self, OwnershipMode, OwnershipReport, OwnershipSpec};
use mongodb::bson::oid::ObjectId;
use serde::Serialize;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

#[derive(Error, Debug)]
pub enum JobError {
    #[error("Configuration error: {0}")]
    ConfigError(String),

    #[error("Storage error: {0}")]
    StorageError(String),

    #[error("File transfer failed: {0}")]
    FileTransferFailed(String),

    #[error("Callback failed: {0}")]
    CallbackFailed(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, JobError>;

/// Transfer result for callback
#[derive(Debug, Serialize, Clone)]
pub struct TransferResult {
    pub success: bool,
    pub files_transferred: usize,
    pub total_bytes: u64,
    /// The inbox was fully removed after the commit. `false` means the data
    /// is published but files were left in the inbox; Citadel records it on
    /// the job (`inbox_cleanup_incomplete`).
    pub cleanup_complete: bool,
    /// Why the run failed, when it is known (e.g. a take-ownership code).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<WorkerFailure>,
}

impl TransferResult {
    /// A run that failed before doing any work, for `error`.
    fn failed_with(error: WorkerFailure) -> Self {
        Self {
            success: false,
            files_transferred: 0,
            total_bytes: 0,
            cleanup_complete: true,
            error: Some(error),
        }
    }
}

/// Job configuration from environment
#[derive(Debug, Clone)]
pub struct JobConfig {
    pub job_id: String,
    pub job_type: String,
    pub inbox_id: ObjectId,
    pub inbox_path: PathBuf,
    /// Publish destination; required for `publish_inbox`, unused by delete.
    pub warehouse_path: Option<PathBuf>,
    pub callback_url: String,
    /// This job's key (`CITADEL_JOB_KEY_FILE`).
    pub job_key_file: PathBuf,
    /// The inbox's declared size (`INBOX_DECLARED_BYTES`, publish only;
    /// absent when the inbox declared none). Architecture decision 26.
    pub declared_bytes: Option<u64>,
    pub transfer_parallelism: usize,
    pub transfer_chunk_size_mb: usize,
    pub progress_update_interval_secs: u64,
    /// The take-ownership check (DESIGN_GOALS F11); `None` when
    /// `CITADEL_INBOX_OWNERSHIP=off`.
    pub ownership: Option<OwnershipCheck>,
}

/// What the main run needs to confirm that the inbox was taken over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnershipCheck {
    /// The init container's report (`CITADEL_OWNERSHIP_REPORT`).
    pub report_path: PathBuf,
    /// This process's uid, the new owner (`CITADEL_SERVICE_UID`).
    pub service_uid: u32,
}

/// Parse an optional service id variable (default 1000).
fn service_id<F: Fn(&str) -> Option<String>>(lookup: &F, name: &str) -> Result<u32> {
    match lookup(name) {
        None => Ok(1000),
        Some(raw) => citadel::config::parse_service_id(name, &raw)
            .map_err(|e| JobError::ConfigError(e.to_string())),
    }
}

/// `CITADEL_OWNERSHIP_REPORT`, or its default.
fn report_path<F: Fn(&str) -> Option<String>>(lookup: &F) -> PathBuf {
    lookup("CITADEL_OWNERSHIP_REPORT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(ownership::DEFAULT_REPORT_PATH))
}

impl JobConfig {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|name| env::var(name).ok())
    }

    /// Parse the job configuration from `lookup` (testable without touching
    /// the process environment). Numeric settings must be positive integers;
    /// a malformed or zero value is a `ConfigError` naming the variable
    /// (previously it silently fell back to the default, misconfiguring the
    /// transfer; a zero interval would also panic `tokio::time::interval`).
    pub fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let positive = |name: &str, default: u64| -> Result<u64> {
            match lookup(name) {
                None => Ok(default),
                Some(raw) => match raw.trim().parse::<u64>() {
                    Ok(n) if n >= 1 => Ok(n),
                    _ => Err(JobError::ConfigError(format!(
                        "{name} must be a positive integer, got '{raw}'"
                    ))),
                },
            }
        };
        let required = |name: &str| -> Result<String> {
            lookup(name).ok_or_else(|| JobError::ConfigError(format!("Missing {name}")))
        };

        Ok(Self {
            job_id: required("JOB_ID")?,
            job_type: required("JOB_TYPE")?,
            inbox_id: {
                let raw = required("INBOX_ID")?;
                ObjectId::parse_str(raw.trim()).map_err(|_| {
                    JobError::ConfigError(format!(
                        "INBOX_ID must be a MongoDB ObjectId, got '{raw}'"
                    ))
                })?
            },
            inbox_path: PathBuf::from(required("INBOX_PATH")?),
            warehouse_path: {
                let path = lookup("WAREHOUSE_PATH").map(PathBuf::from);
                if path.is_none() && lookup("JOB_TYPE").as_deref() == Some("publish_inbox") {
                    return Err(JobError::ConfigError(
                        "Missing WAREHOUSE_PATH (required for publish_inbox)".to_string(),
                    ));
                }
                path
            },
            callback_url: lookup("CITADEL_CALLBACK_URL")
                .unwrap_or_else(|| "http://localhost:8081/api/v1/job/callback".to_string()),
            declared_bytes: match lookup("INBOX_DECLARED_BYTES") {
                None => None,
                Some(raw) => Some(raw.trim().parse::<u64>().map_err(|_| {
                    JobError::ConfigError(format!(
                        "INBOX_DECLARED_BYTES must be a number of bytes, got '{raw}'"
                    ))
                })?),
            },
            job_key_file: lookup("CITADEL_JOB_KEY_FILE")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/citadel/job-key/job-key")),
            transfer_parallelism: positive("CITADEL_TRANSFER_PARALLELISM", 4)? as usize,
            transfer_chunk_size_mb: positive("CITADEL_TRANSFER_CHUNK_SIZE_MB", 16)? as usize,
            progress_update_interval_secs: positive("CITADEL_PROGRESS_UPDATE_INTERVAL_SECS", 30)?,
            ownership: {
                let testing = common::config::is_testing_mode(&lookup);
                let mode = match lookup("CITADEL_INBOX_OWNERSHIP") {
                    None => InboxOwnership::Enforce,
                    Some(v) => citadel::config::parse_inbox_ownership(&v, testing)
                        .map_err(|e| JobError::ConfigError(e.to_string()))?,
                };
                match mode {
                    InboxOwnership::Off => None,
                    InboxOwnership::Enforce => Some(OwnershipCheck {
                        report_path: report_path(&lookup),
                        service_uid: service_id(&lookup, "CITADEL_SERVICE_UID")?,
                    }),
                }
            },
        })
    }

    /// Base URL of the Citadel service (`CITADEL_CALLBACK_URL` minus the
    /// `/api/v1/job/callback` suffix), used to reach other endpoints such as
    /// `POST /api/v1/job/progress`.
    fn citadel_base_url(&self) -> String {
        let cb = self.callback_url.trim_end_matches('/');
        cb.trim_end_matches("/api/v1/job/callback").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_callback_url(url: &str) -> JobConfig {
        // from_env needs JOB_ID etc.; build a minimal config directly for the
        // pure helper under test.
        JobConfig {
            job_id: "test-job".to_string(),
            job_type: "publish_inbox".to_string(),
            inbox_id: ObjectId::parse_str("000000000000000000000000").unwrap(),
            inbox_path: PathBuf::from("/tmp/inbox"),
            warehouse_path: Some(PathBuf::from("/tmp/warehouse")),
            callback_url: url.to_string(),
            job_key_file: PathBuf::from("/tmp/job-key"),
            declared_bytes: None,
            transfer_parallelism: 4,
            transfer_chunk_size_mb: 16,
            progress_update_interval_secs: 30,
            ownership: None,
        }
    }

    fn sample_result() -> TransferResult {
        TransferResult {
            success: true,
            files_transferred: 1,
            total_bytes: 10,
            cleanup_complete: true,
            error: None,
        }
    }

    /// Regression: the callback timestamp must be the send time,
    /// not the job start time, or callbacks of jobs > 5 min are rejected.
    #[test]
    fn test_callback_request_uses_send_time_and_given_nonce() {
        let sent_at = Utc::now() + chrono::Duration::hours(2);
        let req = build_callback_request(
            "job-1",
            "completed",
            &sample_result(),
            sent_at,
            "n-1".into(),
        );
        assert_eq!(req.timestamp, sent_at);
        assert_eq!(req.nonce, "n-1");
        assert_eq!(req.job_id, "job-1");
        assert_eq!(req.status, "completed");
    }

    #[test]
    fn test_progress_request_uses_send_time_and_given_nonce() {
        let progress = citadel::jobs::types::JobProgress::default();
        let sent_at = Utc::now();
        let req = build_progress_request("job-1", &progress, sent_at, "n-2".into());
        assert_eq!(req.timestamp, sent_at);
        assert_eq!(req.nonce, "n-2");
    }

    fn job_vars(extra: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        let mut m: std::collections::HashMap<String, String> = [
            ("JOB_ID", "j"),
            ("JOB_TYPE", "publish_inbox"),
            ("INBOX_ID", "000000000000000000000000"),
            ("INBOX_PATH", "/i"),
            ("WAREHOUSE_PATH", "/w"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        for (k, v) in extra {
            m.insert(k.to_string(), v.to_string());
        }
        m
    }

    #[test]
    fn test_job_config_defaults() {
        let vars = job_vars(&[]);
        let c = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert_eq!(c.transfer_parallelism, 4);
        assert_eq!(c.transfer_chunk_size_mb, 16);
        assert_eq!(c.progress_update_interval_secs, 30);
    }

    /// Malformed/zero numbers are errors, not defaults.
    #[test]
    fn test_job_config_rejects_malformed_or_zero_numbers() {
        for var in [
            "CITADEL_TRANSFER_PARALLELISM",
            "CITADEL_TRANSFER_CHUNK_SIZE_MB",
            "CITADEL_PROGRESS_UPDATE_INTERVAL_SECS",
        ] {
            for bad in ["abc", "0", "-3"] {
                let vars = job_vars(&[(var, bad)]);
                let err = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
                assert!(err.to_string().contains(var), "{var}={bad}: {err}");
            }
        }
    }

    #[test]
    fn test_job_config_missing_required_names_variable() {
        let mut vars = job_vars(&[]);
        vars.remove("INBOX_PATH");
        let err = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
        assert!(err.to_string().contains("INBOX_PATH"), "{err}");
    }

    /// S2: the bail-out decision comes from Citadel's progress response.
    /// Only an explicit `stop` stops; no answer or `stop: false` carries on.
    #[test]
    fn test_bail_out_reason() {
        use citadel::handlers::job_progress::JobProgressResponse;
        assert_eq!(bail_out_reason(None), None);
        assert_eq!(bail_out_reason(Some(JobProgressResponse::proceed())), None);
        assert_eq!(
            bail_out_reason(Some(JobProgressResponse::stop("inbox failed"))),
            Some("inbox failed".to_string())
        );
        // Older/partial answers: `stop` defaults to false.
        let answer: JobProgressResponse =
            serde_json::from_str(r#"{"acknowledged": true}"#).unwrap();
        assert_eq!(bail_out_reason(Some(answer)), None);
        let answer: JobProgressResponse =
            serde_json::from_str(r#"{"acknowledged": true, "stop": true}"#).unwrap();
        assert_eq!(
            bail_out_reason(Some(answer)).as_deref(),
            Some("no reason given")
        );
    }

    /// The id is parsed once at startup, so a bad id fails loudly.
    /// Architecture decision 26: the declared size arrives as
    /// `INBOX_DECLARED_BYTES` (absent: not declared), and a byte-budget
    /// failure becomes its forwarded code.
    #[test]
    fn test_declared_bytes_and_byte_limit_failure() {
        use citadel::storage::transfer::{ByteBudget, ByteLimitKind, TransferError};
        let c = JobConfig::from_lookup(|n| job_vars(&[]).get(n).cloned()).unwrap();
        assert_eq!(c.declared_bytes, None);
        let vars = job_vars(&[("INBOX_DECLARED_BYTES", "1024")]);
        let c = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert_eq!(c.declared_bytes, Some(1024));
        let vars = job_vars(&[("INBOX_DECLARED_BYTES", "lots")]);
        let err = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
        assert!(err.to_string().contains("INBOX_DECLARED_BYTES"), "{err}");

        let budget = ByteBudget {
            limit: 10,
            kind: ByteLimitKind::Declared,
        };
        let wrapped = TransferError::TransferFailed {
            errors: vec![TransferError::ByteLimitExceeded(budget)],
            audit_events: vec![],
        };
        let failure = byte_limit_failure(&wrapped).unwrap();
        assert_eq!(failure.code, "declared_size_exceeded");
        assert!(byte_limit_failure(&TransferError::MaxTotalFilesExceeded(1)).is_none());
    }

    #[test]
    fn test_job_config_parses_inbox_id_as_object_id() {
        let vars = job_vars(&[("INBOX_ID", "65a1b2c3d4e5f6a7b8c9d0e1")]);
        let c = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert_eq!(c.inbox_id.to_hex(), "65a1b2c3d4e5f6a7b8c9d0e1");

        for bad in ["not-an-id", "", "123"] {
            let vars = job_vars(&[("INBOX_ID", bad)]);
            let err = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
            assert!(err.to_string().contains("INBOX_ID"), "{bad}: {err}");
        }
    }

    /// WAREHOUSE_PATH is required for publish and optional for delete
    /// (delete jobs only remove the inbox).
    #[test]
    fn test_job_config_warehouse_path_only_required_for_publish() {
        let mut vars = job_vars(&[]);
        vars.remove("WAREHOUSE_PATH");
        let err = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
        assert!(err.to_string().contains("WAREHOUSE_PATH"), "{err}");

        vars.insert("JOB_TYPE".into(), "delete_inbox".into());
        let c = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert!(c.warehouse_path.is_none());
    }

    /// A run stopped by SIGTERM reports `interrupted`, unless it
    /// finished successfully (then the commit must be recorded).
    #[test]
    fn test_callback_status() {
        assert_eq!(callback_status(true, false), "completed");
        assert_eq!(callback_status(true, true), "completed");
        assert_eq!(callback_status(false, true), "interrupted");
        assert_eq!(callback_status(false, false), "failed");
    }

    /// Deleting is safe to repeat, and works on an inbox an interrupted
    /// publish left read-only.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delete_inbox_dir_is_rerun_safe() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let inbox = root.path().join("inbox");
        std::fs::create_dir_all(inbox.join("sub")).unwrap();
        std::fs::write(inbox.join("sub/f"), "x").unwrap();
        std::fs::write(inbox.join("g"), "y").unwrap();
        std::fs::set_permissions(&inbox, std::fs::Permissions::from_mode(0o555)).unwrap();

        delete_inbox_dir(&inbox).await.unwrap();
        assert!(!inbox.exists());
        // Already gone: still success.
        delete_inbox_dir(&inbox).await.unwrap();
    }

    /// Progress retries wait 1 s, then 2 s, as documented.
    #[test]
    fn test_progress_retry_delay() {
        assert_eq!(progress_retry_delay(1), Duration::from_secs(1));
        assert_eq!(progress_retry_delay(2), Duration::from_secs(2));
    }

    /// F11: ownership is enforced by default; `off` needs testing mode.
    #[test]
    fn test_job_config_ownership() {
        let c = JobConfig::from_lookup(|n| job_vars(&[]).get(n).cloned()).unwrap();
        assert_eq!(
            c.ownership,
            Some(OwnershipCheck {
                report_path: PathBuf::from("/run/citadel/ownership.json"),
                service_uid: 1000,
            })
        );

        let vars = job_vars(&[
            ("CITADEL_OWNERSHIP_REPORT", "/r.json"),
            ("CITADEL_SERVICE_UID", "2001"),
        ]);
        let c = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        let check = c.ownership.unwrap();
        assert_eq!(
            (check.report_path, check.service_uid),
            (PathBuf::from("/r.json"), 2001)
        );

        let vars = job_vars(&[("CITADEL_INBOX_OWNERSHIP", "off")]);
        let err = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
        assert!(err.to_string().contains("CITADEL_INBOX_OWNERSHIP"), "{err}");

        let vars = job_vars(&[("CITADEL_INBOX_OWNERSHIP", "off"), ("CI_TESTING", "1")]);
        let c = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert!(c.ownership.is_none());
    }

    #[test]
    fn test_take_ownership_config() {
        let vars = job_vars(&[
            ("INBOX_OWNER_UID", "5000"),
            ("CITADEL_SERVICE_UID", "2001"),
            ("CITADEL_SERVICE_GID", "2002"),
        ]);
        let c = TakeOwnershipConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert_eq!(c.inbox_path, PathBuf::from("/i"));
        assert_eq!(
            (
                c.spec.owner_uid,
                c.spec.service_uid,
                c.spec.service_gid,
                c.spec.mode
            ),
            (5000, 2001, 2002, OwnershipMode::Publish)
        );

        // A publish must know the owner; a delete can do without.
        let vars = job_vars(&[]);
        let err = TakeOwnershipConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
        assert!(err.to_string().contains("INBOX_OWNER_UID"), "{err}");
        let vars = job_vars(&[("JOB_TYPE", "delete_inbox")]);
        let c = TakeOwnershipConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert_eq!(
            (c.spec.owner_uid, c.spec.mode),
            (u32::MAX, OwnershipMode::Delete)
        );

        // The owner must be an acceptable id (`common::ids`): a publish
        // refuses root, `nobody` and ids outside the range; a delete goes on
        // without an owner.
        for bad in ["0", "999", "65534", "70000", "4294967295"] {
            let vars = job_vars(&[("INBOX_OWNER_UID", bad)]);
            let err = TakeOwnershipConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
            assert!(err.to_string().contains("INBOX_OWNER_UID"), "{bad}: {err}");
            let vars = job_vars(&[("INBOX_OWNER_UID", bad), ("JOB_TYPE", "delete_inbox")]);
            let c = TakeOwnershipConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
            assert_eq!(c.spec.owner_uid, u32::MAX, "{bad}");
        }
        // The range comes from Citadel.
        let vars = job_vars(&[
            ("INBOX_OWNER_UID", "70000"),
            ("CITADEL_OWNER_MAX_ID", "100000"),
        ]);
        assert_eq!(
            TakeOwnershipConfig::from_lookup(|n| vars.get(n).cloned())
                .unwrap()
                .spec
                .owner_uid,
            70000
        );

        for (k, v) in [
            ("INBOX_OWNER_UID", "x"),
            ("CITADEL_SERVICE_UID", "0"),
            ("JOB_TYPE", "other"),
            ("CITADEL_OWNER_MIN_ID", "0"),
            ("CITADEL_OWNER_MAX_ID", "x"),
        ] {
            let vars = job_vars(&[("INBOX_OWNER_UID", "5000"), (k, v)]);
            assert!(
                TakeOwnershipConfig::from_lookup(|n| vars.get(n).cloned()).is_err(),
                "{k}={v}"
            );
        }
    }

    /// The main run continues only with a successful report and a
    /// service-owned inbox; it changes nothing itself.
    #[cfg(unix)]
    #[test]
    fn test_verify_ownership() {
        use citadel::storage::ownership::{OwnershipReport, write_report};
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { nix::libc::getuid() };
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        let check = OwnershipCheck {
            report_path: dir.path().join("ownership.json"),
            service_uid: uid,
        };

        let failure = verify_ownership(&check, &inbox).unwrap_err();
        assert_eq!(failure.code, "ownership_not_taken");

        let refused = OwnershipReport {
            ok: false,
            code: Some("hard_link".into()),
            message: Some("x has 2 hard links".into()),
            summary: Default::default(),
        };
        write_report(&check.report_path, &refused).unwrap();
        let failure = verify_ownership(&check, &inbox).unwrap_err();
        assert_eq!(
            failure,
            WorkerFailure {
                code: "hard_link".into(),
                message: "x has 2 hard links".into()
            }
        );

        let ok = OwnershipReport::from_result(&Ok(Default::default()));
        write_report(&check.report_path, &ok).unwrap();
        verify_ownership(&check, &inbox).unwrap();

        // A successful report for an inbox the service does not own (the
        // report is not about this inbox) is refused.
        let other = OwnershipCheck {
            service_uid: uid.wrapping_add(1),
            ..check
        };
        let failure = verify_ownership(&other, &inbox).unwrap_err();
        assert_eq!(failure.code, "ownership_not_taken");
    }

    /// The failure code travels in the callback (`result.error`).
    #[test]
    fn test_failure_is_serialized_in_callback() {
        let result = TransferResult::failed_with(WorkerFailure {
            code: "foreign_owner".into(),
            message: "m".into(),
        });
        let json = serde_json::to_value(build_callback_request(
            "j",
            "failed",
            &result,
            Utc::now(),
            "n".into(),
        ))
        .unwrap();
        assert_eq!(json["result"]["error"]["code"], "foreign_owner");
        let ok = serde_json::to_value(sample_result()).unwrap();
        assert!(ok.get("error").is_none());
    }

    #[test]
    fn test_citadel_base_url_strips_callback_suffix() {
        let config = config_with_callback_url("http://localhost:8081/api/v1/job/callback");
        assert_eq!(config.citadel_base_url(), "http://localhost:8081");
    }

    #[test]
    fn test_citadel_base_url_trailing_slash() {
        let config = config_with_callback_url("http://citadel:8081/api/v1/job/callback/");
        assert_eq!(config.citadel_base_url(), "http://citadel:8081");
    }

    #[test]
    fn test_citadel_base_url_unknown_suffix_unchanged() {
        let config = config_with_callback_url("http://citadel:8081/something/else");
        assert_eq!(
            config.citadel_base_url(),
            "http://citadel:8081/something/else"
        );
    }
}

/// Settings of `citadel-job take-ownership` (module docs).
#[derive(Debug, Clone)]
pub struct TakeOwnershipConfig {
    pub inbox_path: PathBuf,
    pub spec: OwnershipSpec,
    pub report_path: PathBuf,
}

impl TakeOwnershipConfig {
    /// Parse from `lookup`. `INBOX_OWNER_UID` is required for a publish (it
    /// decides which entries are the user's); a delete without it only
    /// takes over directories and service-owned entries.
    pub fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let required = |name: &str| -> Result<String> {
            lookup(name).ok_or_else(|| JobError::ConfigError(format!("Missing {name}")))
        };
        let job_type = required("JOB_TYPE")?;
        let mode = OwnershipMode::for_job_type(&job_type).ok_or_else(|| {
            JobError::ConfigError(format!("JOB_TYPE '{job_type}' has no take-ownership step"))
        })?;
        // Accepted owner ids (`common::ids`), forwarded by Citadel.
        let ids = {
            let id = |name: &str, default: u32| -> Result<u32> {
                match lookup(name) {
                    None => Ok(default),
                    Some(raw) => raw.trim().parse().map_err(|_| {
                        JobError::ConfigError(format!("{name} must be a number, got '{raw}'"))
                    }),
                }
            };
            common::ids::IdRange::new(
                id("CITADEL_OWNER_MIN_ID", common::ids::DEFAULT_MIN_ID)?,
                id("CITADEL_OWNER_MAX_ID", common::ids::DEFAULT_MAX_ID)?,
            )
            .map_err(JobError::ConfigError)?
        };
        let owner_uid = match (lookup("INBOX_OWNER_UID"), mode) {
            (Some(raw), _) => {
                let uid = raw.trim().parse::<u32>().map_err(|_| {
                    JobError::ConfigError(format!(
                        "INBOX_OWNER_UID must be a numeric uid, got '{raw}'"
                    ))
                })?;
                match (ids.check(uid), mode) {
                    (Ok(()), _) => uid,
                    // A bad owner (e.g. a database row with uid 0) must not
                    // make another account's files count as the user's.
                    (Err(e), OwnershipMode::Publish) => {
                        return Err(JobError::ConfigError(format!("INBOX_OWNER_UID: {e}")));
                    }
                    // A delete must still be possible: treat it as having no
                    // owner (only directories and service-owned entries).
                    (Err(e), OwnershipMode::Delete) => {
                        warn!("INBOX_OWNER_UID ignored for the delete: {}", e);
                        u32::MAX
                    }
                }
            }
            (None, OwnershipMode::Publish) => {
                return Err(JobError::ConfigError(
                    "Missing INBOX_OWNER_UID (required for publish_inbox)".to_string(),
                ));
            }
            // Matches no real user: only directories and entries the
            // service already owns are taken over.
            (None, OwnershipMode::Delete) => u32::MAX,
        };
        Ok(Self {
            inbox_path: PathBuf::from(required("INBOX_PATH")?),
            spec: OwnershipSpec {
                owner_uid,
                service_uid: service_id(&lookup, "CITADEL_SERVICE_UID")?,
                service_gid: service_id(&lookup, "CITADEL_SERVICE_GID")?,
                mode,
            },
            report_path: report_path(&lookup),
        })
    }
}

/// `citadel-job take-ownership`: walk, then write the report. Returns the
/// process exit code: 0 whenever a report was written (the verdict is in the
/// report), 1 if not even that was possible.
fn run_take_ownership() -> i32 {
    let lookup = |name: &str| env::var(name).ok();
    let (report, report_path) = match TakeOwnershipConfig::from_lookup(lookup) {
        Ok(config) => {
            info!(
                "Taking ownership of {:?} for uid {}:{} ({:?}, owner uid {})",
                config.inbox_path,
                config.spec.service_uid,
                config.spec.service_gid,
                config.spec.mode,
                config.spec.owner_uid
            );
            let result = ownership::take_ownership(&config.inbox_path, &config.spec);
            match &result {
                Ok(summary) => info!("Took ownership: {:?}", summary),
                Err(e) if e.is_security_event() => {
                    // Audit trail: a user planted something they do not own.
                    error!(
                        target: "citadel::security_audit",
                        job_id = %env::var("JOB_ID").unwrap_or_default(),
                        code = e.code(),
                        "Inbox take-over refused: {}", e
                    );
                }
                Err(e) => error!("Taking ownership failed: {}", e),
            }
            (OwnershipReport::from_result(&result), config.report_path)
        }
        Err(e) => {
            error!("Invalid take-ownership configuration: {}", e);
            let report = OwnershipReport {
                ok: false,
                code: Some(ownership::OWNERSHIP_FAILED_CODE.to_string()),
                message: Some(e.to_string()),
                summary: Default::default(),
            };
            (report, report_path(&lookup))
        }
    };
    match ownership::write_report(&report_path, &report) {
        Ok(()) => 0,
        Err(e) => {
            error!("Cannot write ownership report {:?}: {}", report_path, e);
            1
        }
    }
}

/// Before a publish/delete: confirm the init container took the inbox over
/// (its report, then the inbox owner: `storage::ownership::check_taken_over`).
/// The init container has already fixed every mode.
fn verify_ownership(
    check: &OwnershipCheck,
    inbox: &std::path::Path,
) -> std::result::Result<(), WorkerFailure> {
    let report = ownership::read_report(&check.report_path).map_err(|e| WorkerFailure {
        code: ownership::OWNERSHIP_NOT_TAKEN_CODE.to_string(),
        message: format!("No take-ownership report: {e}"),
    })?;
    if !report.ok {
        return Err(WorkerFailure {
            code: report
                .code
                .unwrap_or_else(|| ownership::OWNERSHIP_FAILED_CODE.to_string()),
            message: report
                .message
                .unwrap_or_else(|| "Taking ownership of the inbox failed".to_string()),
        });
    }
    ownership::check_taken_over(inbox, check.service_uid).map_err(|e| WorkerFailure {
        code: ownership::OWNERSHIP_NOT_TAKEN_CODE.to_string(),
        message: format!("Inbox not taken over: {e}"),
    })
}

/// Callback request to Citadel API
#[derive(Debug, Serialize)]
pub struct CallbackRequest {
    pub job_id: String,
    pub status: String,
    pub timestamp: DateTime<Utc>,
    pub nonce: String,
    pub result: Option<TransferResult>,
}

/// Build a callback request stamped with `now` and `nonce`.
///
/// The worker owns replay-protection values (decision recorded in
/// `citadel/src/docs/security-considerations.md`): every send attempt gets a
/// fresh timestamp and nonce. Citadel rejects timestamps older than
/// `NONCE_TTL_SECS` (300 s), so a timestamp captured at job start would make
/// the completion callback of any job longer than 5 minutes fail, and a
/// reused nonce would make a retry look like a replay.
fn build_callback_request(
    job_id: &str,
    status: &str,
    result: &TransferResult,
    now: DateTime<Utc>,
    nonce: String,
) -> CallbackRequest {
    CallbackRequest {
        job_id: job_id.to_string(),
        status: status.to_string(),
        timestamp: now,
        nonce,
        result: Some(result.clone()),
    }
}

/// Send callback to Citadel API with job result (one attempt; fresh
/// timestamp + nonce per call).
async fn send_callback(config: &JobConfig, status: &str, result: &TransferResult) -> Result<()> {
    let callback_request = build_callback_request(
        &config.job_id,
        status,
        result,
        Utc::now(),
        uuid::Uuid::new_v4().to_string(),
    );

    let client = reqwest::Client::builder()
        // Never follow redirects: the configured URL is the only target
        // (a redirect could downgrade to http or leave the trusted host).
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| JobError::CallbackFailed(format!("Failed to build HTTP client: {}", e)))?;

    let response = signed_post(
        &client,
        &config.callback_url,
        &read_job_key(config)?,
        &callback_request,
    )?
    .send()
    .await
    .map_err(|e| JobError::CallbackFailed(format!("Failed to send callback: {}", e)))?;

    if !response.status().is_success() {
        return Err(JobError::CallbackFailed(format!(
            "Callback returned status: {}",
            response.status()
        )));
    }

    info!("Successfully sent callback to Citadel API");
    Ok(())
}

/// This job's key (`CITADEL_JOB_KEY_FILE`). There is no environment
/// fallback: a key in the environment would be visible in the pod spec.
fn read_job_key(config: &JobConfig) -> Result<String> {
    let key = std::fs::read_to_string(&config.job_key_file).map_err(|e| {
        JobError::CallbackFailed(format!(
            "Cannot read the job key {:?}: {e}",
            config.job_key_file
        ))
    })?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err(JobError::CallbackFailed(format!(
            "The job key {:?} is empty",
            config.job_key_file
        )));
    }
    Ok(key)
}

/// A POST of `body` as JSON to `url`, signed with this job's key
/// (`citadel::jobs::job_key`). The signature covers the exact bytes sent.
fn signed_post<T: Serialize>(
    client: &reqwest::Client,
    url: &str,
    key: &str,
    body: &T,
) -> Result<reqwest::RequestBuilder> {
    use citadel::jobs::job_key::{SIGNATURE_HEADER, sign_request};
    let bytes = serde_json::to_vec(body)
        .map_err(|e| JobError::CallbackFailed(format!("Cannot encode the request: {e}")))?;
    let path = reqwest::Url::parse(url)
        .map_err(|e| JobError::CallbackFailed(format!("Invalid URL {url}: {e}")))?
        .path()
        .to_string();
    Ok(client
        .post(url)
        .header(SIGNATURE_HEADER, sign_request(key, "POST", &path, &bytes))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(bytes))
}

// ---------------------------------------------------------------------------
// Progress reporting to Citadel (P4.1 / D9)
// ---------------------------------------------------------------------------

/// Progress report POSTed to Citadel's `POST /api/v1/job/progress`.
#[derive(Debug, Serialize)]
struct ProgressRequest {
    job_id: String,
    timestamp: DateTime<Utc>,
    nonce: String,
    total_files: u64,
    processed_files: u64,
    total_bytes: u64,
    transferred_bytes: u64,
    phase: String,
}

/// Build a progress report stamped with `now` and `nonce` (fresh per send
/// attempt, like [`build_callback_request`]).
fn build_progress_request(
    job_id: &str,
    progress: &citadel::jobs::types::JobProgress,
    now: DateTime<Utc>,
    nonce: String,
) -> ProgressRequest {
    ProgressRequest {
        job_id: job_id.to_string(),
        timestamp: now,
        nonce,
        total_files: progress.total_files as u64,
        processed_files: progress.processed_files as u64,
        total_bytes: progress.total_bytes,
        transferred_bytes: progress.processed_bytes,
        phase: progress.phase.clone(),
    }
}

/// Wait before progress attempt `attempt + 1`: 1 s, then 2 s (it was 2 s /
/// 4 s, unlike the comment and the docs).
fn progress_retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(2_u64.pow(attempt.saturating_sub(1)))
}

/// POST a progress snapshot to Citadel with bounded retry + backoff, and
/// return Citadel's answer (`None` if no attempt got one). Never fails the
/// transfer: after the final attempt the error is logged and the function
/// returns. Each attempt carries a fresh timestamp and nonce.
async fn send_progress(
    config: &JobConfig,
    progress: &citadel::jobs::types::JobProgress,
) -> Option<JobProgressResponse> {
    let url = format!("{}/api/v1/job/progress", config.citadel_base_url());

    let client = match reqwest::Client::builder()
        // Never follow redirects: the configured URL is the only target
        // (a redirect could downgrade to http or leave the trusted host).
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Failed to build progress client: {}", e);
            return None;
        }
    };

    let key = match read_job_key(config) {
        Ok(key) => key,
        Err(e) => {
            warn!("Progress report for job {} not sent: {}", config.job_id, e);
            return None;
        }
    };

    // Bounded retry with exponential backoff (1s, 2s).
    let mut attempt = 0;
    loop {
        let body = build_progress_request(
            &config.job_id,
            progress,
            Utc::now(),
            uuid::Uuid::new_v4().to_string(),
        );
        let result = match signed_post(&client, &url, &key, &body) {
            Ok(req) => req.send().await.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };

        match result {
            Ok(resp) if resp.status().is_success() => {
                info!(
                    "Reported progress for job {} (files {}/{}, bytes {}/{})",
                    config.job_id,
                    body.processed_files,
                    body.total_files,
                    body.transferred_bytes,
                    body.total_bytes
                );
                return match resp.json::<JobProgressResponse>().await {
                    Ok(answer) => Some(answer),
                    Err(e) => {
                        // An unreadable answer is not a reason to stop.
                        warn!(
                            "Unreadable progress response for job {}: {}",
                            config.job_id, e
                        );
                        None
                    }
                };
            }
            Ok(resp) => {
                warn!(
                    "Progress report for job {} returned status {}",
                    config.job_id,
                    resp.status()
                );
            }
            Err(e) => {
                warn!("Progress report for job {} failed: {}", config.job_id, e);
            }
        }

        attempt += 1;
        if attempt >= 3 {
            warn!(
                "Giving up progress report for job {} after {} attempts",
                config.job_id, attempt
            );
            return None;
        }
        tokio::time::sleep(progress_retry_delay(attempt)).await;
    }
}

/// Handle returned by [`spawn_progress_monitor`] carrying the tracker and
/// the cancellation token the transfer must observe.
struct ProgressMonitor {
    tracker: Arc<citadel::storage::progress::ProgressTracker>,
    cancel: CancellationToken,
}

/// Spawn the progress-report loop for a publish job.
///
/// Progress snapshots are POSTed to Citadel on the progress cadence. If
/// Citadel answers `stop` (the inbox is no longer `publishing`), `cancel`
/// is triggered so the in-flight transfer unwinds. No answer (Citadel
/// unreachable) means carry on.
///
/// The transfer's token is a child of `stop` (cancelled on SIGTERM), so a
/// cancel and a bail-out both stop the transfer.
fn spawn_progress_monitor(config: &JobConfig, stop: &CancellationToken) -> ProgressMonitor {
    let tracker = Arc::new(citadel::storage::progress::ProgressTracker::new(
        0,
        config.progress_update_interval_secs,
    ));
    let cancel = stop.child_token();

    let cfg = config.clone();
    let tracker_for_loop = tracker.clone();
    let cancel_for_loop = cancel.clone();
    tokio::spawn(async move {
        let mut report_interval = tokio::time::interval(Duration::from_secs(
            cfg.progress_update_interval_secs.max(1),
        ));
        // The first `interval` tick fires immediately; consume it so the
        // first report happens one interval in.
        report_interval.tick().await;

        loop {
            tokio::select! {
                _ = cancel_for_loop.cancelled() => return,
                _ = report_interval.tick() => {
                    let p = tracker_for_loop.get_progress().await;
                    if let Some(reason) = bail_out_reason(send_progress(&cfg, &p).await) {
                        warn!("Citadel asked job {} to stop: {}", cfg.job_id, reason);
                        cancel_for_loop.cancel();
                        return;
                    }
                }
            }
        }
    });

    ProgressMonitor { tracker, cancel }
}

/// The reason to stop, if Citadel's answer to a progress report asks for it.
fn bail_out_reason(answer: Option<JobProgressResponse>) -> Option<String> {
    match answer {
        Some(JobProgressResponse {
            stop: true,
            stop_reason,
            ..
        }) => Some(stop_reason.unwrap_or_else(|| "no reason given".to_string())),
        _ => None,
    }
}

/// Callback status for a finished run.
///
/// - success → `completed`, even after SIGTERM: the data was committed and
///   must be recorded;
/// - failure after SIGTERM → `interrupted`, which is not final. Citadel ends
///   the job `cancelled` if it asked for the cancel; otherwise the cluster
///   stopped the pod and Kubernetes starts a replacement that continues the
///   job (rerun-safe transfer);
/// - other failure → `failed`.
fn callback_status(success: bool, stopped_by_signal: bool) -> &'static str {
    match (success, stopped_by_signal) {
        (true, _) => "completed",
        (false, true) => "interrupted",
        (false, false) => "failed",
    }
}

/// Cancel `stop` on SIGTERM. Kubernetes sends SIGTERM when Citadel deletes
/// the Job (cancel), and the mock executor does the same; the transfer then
/// stops through its normal cancellation path and the job still reports.
fn stop_on_sigterm() -> CancellationToken {
    let stop = CancellationToken::new();
    #[cfg(unix)]
    {
        let stop = stop.clone();
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::spawn(async move {
                    if sigterm.recv().await.is_some() {
                        warn!("SIGTERM received; stopping the job");
                        stop.cancel();
                    }
                });
            }
            Err(e) => warn!("Cannot listen for SIGTERM: {}", e),
        }
    }
    stop
}

fn main() {
    tracing_subscriber::fmt::init();
    // The init-container step needs no runtime and no network.
    if env::args().nth(1).as_deref() == Some("take-ownership") {
        std::process::exit(run_take_ownership());
    }
    // Warehouse permission policy: published data is world-readable and
    // writable only by the service account (files 0644, directories 0755),
    // whatever umask the container image sets.
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022));
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build the tokio runtime")
        .block_on(run_job());
}

/// The publish/delete run (the main container).
async fn run_job() {
    let stop = stop_on_sigterm();

    let config = match JobConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to load job configuration: {}", e);
            std::process::exit(1);
        }
    };

    info!(
        "Starting job {} of type {} (parallelism={}, chunk_size={}MB)",
        config.job_id, config.job_type, config.transfer_parallelism, config.transfer_chunk_size_mb
    );
    info!("Inbox path: {:?}", config.inbox_path);
    info!("Warehouse path: {:?}", config.warehouse_path);

    // The inbox must be the service account's before any work (F11).
    let ownership_failure = match (
        &config.ownership,
        OwnershipMode::for_job_type(&config.job_type),
    ) {
        (Some(check), Some(_)) => verify_ownership(check, &config.inbox_path).err(),
        _ => None,
    };

    // Execute based on job type
    let callback_result = match (ownership_failure, config.job_type.as_str()) {
        (Some(failure), _) => {
            error!("Inbox ownership: {} ({})", failure.message, failure.code);
            TransferResult::failed_with(failure)
        }
        (None, "publish_inbox") => execute_publish(&config, &stop).await,
        (None, "delete_inbox") => execute_delete(&config).await,
        (None, _) => {
            error!("Unknown job type: {}", config.job_type);
            TransferResult {
                success: false,
                files_transferred: 0,
                total_bytes: 0,
                cleanup_complete: true,
                error: None,
            }
        }
    };

    // Send callback to Citadel. A run stopped by SIGTERM reports
    // `cancelled`; Citadel decides whether that was a requested cancel.
    let status = callback_status(callback_result.success, stop.is_cancelled());

    if let Err(e) = send_callback(&config, status, &callback_result).await {
        error!("Failed to send callback (retrying 2 more times): {}", e);
        // Retry with exponential backoff
        for attempt in 1..=2 {
            tokio::time::sleep(std::time::Duration::from_secs(2_u64.pow(attempt))).await;
            if let Err(e2) = send_callback(&config, status, &callback_result).await {
                error!("Callback retry {} failed: {}", attempt, e2);
            } else {
                info!("Callback retry {} succeeded", attempt);
                break;
            }
        }
    }

    info!("Job {} completed with status: {}", config.job_id, status);

    if callback_result.success {
        std::process::exit(0);
    } else {
        std::process::exit(1);
    }
}

/// Execute a publish (transfer) job
async fn execute_publish(config: &JobConfig, stop: &CancellationToken) -> TransferResult {
    // Load the full Citadel configuration (protected base path + inbox
    // security settings). `from_env` only fails on malformed values; the
    // deployment forwards the relevant variables via the job environment.
    let mut citadel_config = match citadel::config::CitadelConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            error!(
                "Failed to load Citadel config for transfer: {}; using defaults",
                e
            );
            citadel::config::CitadelConfig::default()
        }
    };
    // Byte budget (architecture decision 26). Without the global cap (e.g.
    // the defaults above) a publish outside testing mode is refused rather
    // than run unlimited.
    citadel_config.inbox.declared_size = config.declared_bytes;
    if let Err(e) = citadel_config.validate_byte_cap(common::config::testing_mode_from_env()) {
        error!("Refusing to publish: {}", e);
        return TransferResult::failed_with(WorkerFailure {
            code: "configuration_error".to_string(),
            message: e.to_string(),
        });
    }

    // `from_lookup` guarantees WAREHOUSE_PATH for publish jobs.
    let Some(warehouse_path) = config.warehouse_path.as_ref() else {
        error!("publish job has no WAREHOUSE_PATH");
        return TransferResult {
            success: false,
            files_transferred: 0,
            total_bytes: 0,
            cleanup_complete: true,
            error: None,
        };
    };

    let audit_context = citadel::storage::transfer::AuditContext::new(
        Some(config.inbox_id),
        Some(config.job_id.clone()),
    );

    // Wire the ProgressTracker + progress reports / bail-out (D5/P4.1).
    let monitor = spawn_progress_monitor(config, stop);

    match citadel::storage::transfer::transfer_files_with_metrics(
        &config.inbox_path,
        warehouse_path,
        &citadel_config,
        config.transfer_parallelism,
        config.transfer_chunk_size_mb,
        audit_context,
        None,
        Some(monitor.tracker),
        Some(monitor.cancel),
    )
    .await
    {
        Ok(r) => {
            info!(
                "Publish completed: success={}, files={}, bytes={}",
                r.success,
                r.files_transferred.len(),
                r.total_bytes
            );
            TransferResult {
                success: r.success,
                files_transferred: r.files_transferred.len(),
                total_bytes: r.total_bytes,
                cleanup_complete: r.partial_cleanup_completed,
                error: None,
            }
        }
        Err(e) => {
            error!("Publish failed: {}", e);
            // `TransferFailed` wraps every distinct error collected during
            // the run (and the security audit trail); log each one.
            if let citadel::storage::transfer::TransferError::TransferFailed { errors, .. } = &e {
                for err in errors {
                    error!("  - {}", err);
                }
            }
            TransferResult {
                success: false,
                files_transferred: 0,
                total_bytes: 0,
                cleanup_complete: true,
                error: byte_limit_failure(&e),
            }
        }
    }
}

/// The user-facing failure for a publish that exceeded its byte budget
/// (`max_total_bytes_exceeded` / `declared_size_exceeded`, forwarded to
/// Barbican), if that is why `e` failed.
fn byte_limit_failure(e: &citadel::storage::transfer::TransferError) -> Option<WorkerFailure> {
    use citadel::storage::transfer::TransferError;
    let budget = match e {
        TransferError::ByteLimitExceeded(b) => Some(*b),
        TransferError::TransferFailed { errors, .. } => errors.iter().find_map(|e| match e {
            TransferError::ByteLimitExceeded(b) => Some(*b),
            _ => None,
        }),
        _ => None,
    }?;
    Some(WorkerFailure {
        code: budget.code().to_string(),
        message: budget.message(),
    })
}

/// Execute a delete job
async fn execute_delete(config: &JobConfig) -> TransferResult {
    info!("Executing delete job for inbox {:?}", config.inbox_path);
    let success = match delete_inbox_dir(&config.inbox_path).await {
        Ok(()) => {
            info!("Delete completed successfully");
            true
        }
        Err(e) => {
            error!("Delete failed: {}", e);
            false
        }
    };
    TransferResult {
        success,
        files_transferred: 0,
        total_bytes: 0,
        cleanup_complete: true,
        error: None,
    }
}

/// Remove the inbox directory, safe to repeat.
///
/// - Already gone → success: a rerun after the cluster stopped an earlier
///   pod must not fail on work that was done.
/// - A read-only top directory → made owner-writable first, so its entries
///   can be removed (`verify_ownership` already made every directory 0700
///   when ownership is enforced; this covers `off`).
async fn delete_inbox_dir(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Ok(metadata) = tokio::fs::metadata(path).await {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = metadata.permissions();
        permissions.set_mode(permissions.mode() | 0o700);
        tokio::fs::set_permissions(path, permissions).await?;
    }
    match tokio::fs::remove_dir_all(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!("Inbox {:?} is already gone; nothing to delete", path);
            Ok(())
        }
        other => other,
    }
}
