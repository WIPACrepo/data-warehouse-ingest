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
//! - `CITADEL_CALLBACK_SECRET_FILE` - /etc/citadel/secrets/callback-secret
//! - `CITADEL_TRANSFER_PARALLELISM` - 4
//! - `CITADEL_TRANSFER_CHUNK_SIZE_MB` - 16
//! - `CITADEL_JOB_METADATA_POLL_INTERVAL_SECS` - 15
//! - `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` - 30
//! - `CITADEL_PROTECTED_BASE_PATH` - warehouse validation base (from CitadelConfig)
//! - `CITADEL_MONGODB_URI` / `CITADEL_MONGODB_DATABASE` /
//!   `CITADEL_MONGODB_INBOX_COLLECTION` (default `inboxes`) - shared Mongo
//!   (for the metadata bail-out poll)
//! - `CITADEL_INBOX_*` - inbox security settings (see citadel/src/docs/configuration.md)
//!
//! # Progress / metadata polling (P4.1)
//!
//! While a publish transfer runs, `citadel-job` polls the shared MongoDB
//! inbox collection every `CITADEL_JOB_METADATA_POLL_INTERVAL_SECS`, starting
//! one interval after the transfer starts:
//! - **Bail-out**: if the inbox is no longer `publishing`, the transfer is
//!   cancelled via a `CancellationToken` (surfaced as `MetadataChanged`).
//!   Not found or a read error only logs a warning
//!   (`citadel::jobs::metadata_poll`, REVIEW.md rev. 2 B4).
//! - **Progress**: every `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` the current
//!   `ProgressTracker` snapshot is POSTed to Citadel's
//!   `POST /api/v1/job/progress` (X-Callback-Secret auth), which forwards it
//!   to Barbican. Progress-report failures are logged + retried with bounded
//!   backoff and never fail the transfer.

use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use citadel::jobs::metadata_poll::{self, PollDecision};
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

    #[error("Metadata poll detected state change: {0}")]
    MetadataChanged(String),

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
    pub callback_secret_file: PathBuf,
    pub transfer_parallelism: usize,
    pub transfer_chunk_size_mb: usize,
    pub metadata_poll_interval_secs: u64,
    pub progress_update_interval_secs: u64,
    pub mongodb_uri: String,
    pub mongodb_database: String,
    pub mongodb_inbox_collection: String,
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
            callback_secret_file: lookup("CITADEL_CALLBACK_SECRET_FILE")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/citadel/secrets/callback-secret")),
            transfer_parallelism: positive("CITADEL_TRANSFER_PARALLELISM", 4)? as usize,
            transfer_chunk_size_mb: positive("CITADEL_TRANSFER_CHUNK_SIZE_MB", 16)? as usize,
            metadata_poll_interval_secs: positive("CITADEL_JOB_METADATA_POLL_INTERVAL_SECS", 15)?,
            progress_update_interval_secs: positive("CITADEL_PROGRESS_UPDATE_INTERVAL_SECS", 30)?,
            mongodb_uri: lookup("CITADEL_MONGODB_URI")
                .unwrap_or_else(|| "mongodb://localhost:27017".to_string()),
            mongodb_database: lookup("CITADEL_MONGODB_DATABASE")
                .unwrap_or_else(|| "data_warehouse".to_string()),
            mongodb_inbox_collection: match lookup("CITADEL_MONGODB_INBOX_COLLECTION") {
                None => citadel::db::COLLECTION_INBOXES.to_string(),
                Some(v) if v.trim().is_empty() => {
                    return Err(JobError::ConfigError(
                        "CITADEL_MONGODB_INBOX_COLLECTION must not be empty".to_string(),
                    ));
                }
                Some(v) => v,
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
            callback_secret_file: PathBuf::from("/tmp/secret"),
            transfer_parallelism: 4,
            transfer_chunk_size_mb: 16,
            metadata_poll_interval_secs: 15,
            progress_update_interval_secs: 30,
            mongodb_uri: "mongodb://localhost:27017".to_string(),
            mongodb_database: "data_warehouse".to_string(),
            mongodb_inbox_collection: "inboxes".to_string(),
        }
    }

    fn sample_result() -> TransferResult {
        TransferResult {
            success: true,
            files_transferred: 1,
            total_bytes: 10,
            cleanup_complete: true,
        }
    }

    /// Regression (REVIEW #4): the callback timestamp must be the send time,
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
        assert_eq!(c.metadata_poll_interval_secs, 15);
        assert_eq!(c.progress_update_interval_secs, 30);
    }

    /// REVIEW follow-up #4: malformed/zero numbers are errors, not defaults.
    #[test]
    fn test_job_config_rejects_malformed_or_zero_numbers() {
        for var in [
            "CITADEL_TRANSFER_PARALLELISM",
            "CITADEL_TRANSFER_CHUNK_SIZE_MB",
            "CITADEL_JOB_METADATA_POLL_INTERVAL_SECS",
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

    /// B4: the id is parsed once at startup, so a bad id fails loudly instead
    /// of making every metadata poll miss.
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

    #[test]
    fn test_job_config_inbox_collection() {
        let vars = job_vars(&[]);
        let c = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert_eq!(c.mongodb_inbox_collection, "inboxes");

        let vars = job_vars(&[("CITADEL_MONGODB_INBOX_COLLECTION", "inbox_v2")]);
        let c = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap();
        assert_eq!(c.mongodb_inbox_collection, "inbox_v2");

        let vars = job_vars(&[("CITADEL_MONGODB_INBOX_COLLECTION", " ")]);
        let err = JobConfig::from_lookup(|n| vars.get(n).cloned()).unwrap_err();
        assert!(
            err.to_string().contains("CITADEL_MONGODB_INBOX_COLLECTION"),
            "{err}"
        );
    }

    /// B12: WAREHOUSE_PATH is required for publish and optional for delete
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

    /// B11/B16: a run stopped by SIGTERM reports `interrupted`, unless it
    /// finished successfully (then the commit must be recorded).
    #[test]
    fn test_callback_status() {
        assert_eq!(callback_status(true, false), "completed");
        assert_eq!(callback_status(true, true), "completed");
        assert_eq!(callback_status(false, true), "interrupted");
        assert_eq!(callback_status(false, false), "failed");
    }

    /// B16: deleting is safe to repeat, and works on an inbox an interrupted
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

    /// B24: progress retries wait 1 s, then 2 s, as documented.
    #[test]
    fn test_progress_retry_delay() {
        assert_eq!(progress_retry_delay(1), Duration::from_secs(1));
        assert_eq!(progress_retry_delay(2), Duration::from_secs(2));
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
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| JobError::CallbackFailed(format!("Failed to build HTTP client: {}", e)))?;

    let response = client
        .post(&config.callback_url)
        .header("X-Callback-Secret", get_callback_secret(config)?)
        .json(&callback_request)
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

/// Read callback secret from file
fn get_callback_secret(config: &JobConfig) -> Result<String> {
    let secret = env::var("CITADEL_CALLBACK_SECRET")
        .or_else(|_| {
            std::fs::read_to_string(&config.callback_secret_file)
                .map_err(|_| env::VarError::NotPresent)
        })
        .map_err(|_| JobError::CallbackFailed("No callback secret configured".to_string()))?;
    Ok(secret.trim().to_string())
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
/// 4 s, unlike the comment and the docs, B24).
fn progress_retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(2_u64.pow(attempt.saturating_sub(1)))
}

/// POST a progress snapshot to Citadel with bounded retry + backoff.
/// Never fails the transfer: after the final attempt the error is logged and
/// the function returns. Each attempt carries a fresh timestamp and nonce.
async fn send_progress(config: &JobConfig, progress: &citadel::jobs::types::JobProgress) {
    let url = format!("{}/api/v1/job/progress", config.citadel_base_url());

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Failed to build progress client: {}", e);
            return;
        }
    };

    let secret = get_callback_secret(config).unwrap_or_default();

    // Bounded retry with exponential backoff (1s, 2s).
    let mut attempt = 0;
    loop {
        let body = build_progress_request(
            &config.job_id,
            progress,
            Utc::now(),
            uuid::Uuid::new_v4().to_string(),
        );
        let result = client
            .post(&url)
            .header("X-Callback-Secret", &secret)
            .json(&body)
            .send()
            .await;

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
                return;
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
            return;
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

/// Spawn the metadata bail-out poll + progress-report loop for a publish job.
///
/// The poll reads the shared `inboxes` collection; if the inbox is no longer
/// `publishing`, `cancel` is triggered so the in-flight transfer unwinds.
/// Progress snapshots are POSTed to Citadel on the progress cadence.
///
/// The transfer's token is a child of `stop` (cancelled on SIGTERM), so a
/// cancel and a metadata bail-out both stop the transfer.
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
        // Connect to the shared MongoDB. If it is unavailable, log and skip
        // the bail-out poll (progress reporting still works via the tracker).
        let client: Option<Arc<mongodb::Client>> =
            match common::db_setup(&cfg.mongodb_uri, &cfg.mongodb_database).await {
                Ok(c) => Some(Arc::new(c)),
                Err(e) => {
                    warn!(
                        "Failed to connect to MongoDB for metadata poll: {}; bail-out disabled",
                        e
                    );
                    None
                }
            };

        let mut poll_interval =
            tokio::time::interval(Duration::from_secs(cfg.metadata_poll_interval_secs.max(1)));
        let mut report_interval = tokio::time::interval(Duration::from_secs(
            cfg.progress_update_interval_secs.max(1),
        ));
        // The first `interval` tick fires immediately; consume both so the
        // first report and the first metadata poll happen one interval in.
        report_interval.tick().await;
        poll_interval.tick().await;

        loop {
            tokio::select! {
                _ = poll_interval.tick() => {
                    let Some(client) = client.as_ref() else { continue };
                    let inbox_coll = common::db::db_collection::<common::InboxDB>(
                        client, &cfg.mongodb_database, &cfg.mongodb_inbox_collection,
                    );
                    let observation = metadata_poll::observe(&inbox_coll, &cfg.inbox_id).await;
                    match metadata_poll::decide(observation) {
                        PollDecision::Continue => {}
                        PollDecision::Warn(msg) => warn!("Inbox {}: {}", cfg.inbox_id, msg),
                        PollDecision::Cancel(status) => {
                            warn!(
                                "Inbox {} status changed to {:?}; cancelling transfer",
                                cfg.inbox_id, status
                            );
                            cancel_for_loop.cancel();
                            return;
                        }
                    }
                }
                _ = report_interval.tick() => {
                    let p = tracker_for_loop.get_progress().await;
                    send_progress(&cfg, &p).await;
                }
            }
        }
    });

    ProgressMonitor { tracker, cancel }
}

/// Callback status for a finished run (REVIEW.md rev. 2, B11, B16).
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

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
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

    // Execute based on job type
    let callback_result = match config.job_type.as_str() {
        "publish_inbox" => execute_publish(&config, &stop).await,
        "delete_inbox" => execute_delete(&config).await,
        _ => {
            error!("Unknown job type: {}", config.job_type);
            TransferResult {
                success: false,
                files_transferred: 0,
                total_bytes: 0,
                cleanup_complete: true,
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
    let citadel_config = match citadel::config::CitadelConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            error!(
                "Failed to load Citadel config for transfer: {}; using defaults",
                e
            );
            citadel::config::CitadelConfig::default()
        }
    };

    // `from_lookup` guarantees WAREHOUSE_PATH for publish jobs.
    let Some(warehouse_path) = config.warehouse_path.as_ref() else {
        error!("publish job has no WAREHOUSE_PATH");
        return TransferResult {
            success: false,
            files_transferred: 0,
            total_bytes: 0,
            cleanup_complete: true,
        };
    };

    let audit_context = citadel::storage::transfer::AuditContext::new(
        Some(config.inbox_id),
        Some(config.job_id.clone()),
    );

    // Wire the ProgressTracker + metadata bail-out poll (D5/P4.1).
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
            }
        }
    }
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
    }
}

/// Remove the inbox directory, safe to repeat (REVIEW.md rev. 2, B16).
///
/// - Already gone → success: a rerun after the cluster stopped an earlier
///   pod must not fail on work that was done.
/// - Left read-only by an interrupted publish (the inbox lock sets 555) →
///   made owner-writable first, so its entries can be removed.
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
