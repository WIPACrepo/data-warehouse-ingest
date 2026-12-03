//! Finishing a job: one path for every terminal outcome.
//!
//! The callback, the poller's missed-callback settling, and the cancel
//! finaliser all end a job through [`finish_job`]:
//!
//! 1. version-checked terminal write (a concurrent writer wins, P2.3);
//! 2. metrics;
//! 3. catalog → LTA notification for a completed publish;
//! 4. the Barbican transition (`*_complete` / `*_failure`), after which the
//!    job is marked `barbican_synced_at` so the self-heal step stops
//!    re-reading it.
//!
//! [`storage_shows_success`] reads the outcome from the shared storage when
//! the executor no longer knows the job.

use chrono::Utc;
use mongodb::bson::doc;
use tracing::{error, info, warn};

use crate::AppState;
use crate::config::CitadelConfig;
use crate::db::{inboxes_collection, jobs_collection};
use crate::error::{AppError, Result};
use crate::jobs::types::JobType;
use crate::models::{JobDB, JobError, JobResult, JobStatus, TransferResult};

/// A terminal outcome to record.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub status: JobStatus,
    /// Set for `Completed`.
    pub result: Option<JobResult>,
    pub errors: Vec<JobError>,
    /// Bytes for notifications and Barbican (the reported or last known
    /// count).
    pub total_bytes: u64,
    /// Barbican `*_failure` code to send instead of the default for
    /// `status` (`failure_reason`), e.g. `too_many_interruptions`.
    pub barbican_code: Option<&'static str>,
}

impl Outcome {
    /// A completed job with the given counts.
    pub fn completed(files_transferred: usize, total_bytes: u64) -> Self {
        Self {
            status: JobStatus::Completed,
            result: Some(JobResult {
                success: true,
                files_transferred,
                total_bytes,
                completed_at: Utc::now(),
            }),
            errors: Vec::new(),
            total_bytes,
            barbican_code: None,
        }
    }

    /// A non-successful terminal job with one error entry.
    pub fn ended(status: JobStatus, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            result: None,
            errors: vec![JobError {
                code: code.to_string(),
                message: message.into(),
                timestamp: Utc::now(),
            }],
            total_bytes: 0,
            barbican_code: None,
        }
    }

    /// Use `code` as the Barbican `*_failure` code.
    pub fn with_barbican_code(mut self, code: &'static str) -> Self {
        self.barbican_code = Some(code);
        self
    }
}

/// Error code recorded each time the cluster stops a job's pod.
pub const INTERRUPTED_CODE: &str = "interrupted";
/// Code when a job was interrupted more than [`MAX_INTERRUPTIONS`] times.
pub const TOO_MANY_INTERRUPTIONS_CODE: &str = "too_many_interruptions";
/// Cluster interruptions a job survives (Kubernetes replaces the pod each
/// time); the next one ends it as failed. Kubernetes' `Ignore` rule
/// has no limit of its own.
pub const MAX_INTERRUPTIONS: usize = 3;

/// Interruptions recorded on `job` so far.
pub fn interruptions(job: &JobDB) -> usize {
    job.errors
        .iter()
        .filter(|e| e.code == INTERRUPTED_CODE)
        .count()
}

/// Record `outcome` for `job` and propagate it (module docs).
///
/// Returns `Ok(false)` without side effects when the job changed since it
/// was read (`job.version`): someone else finished it.
pub async fn finish_job(state: &AppState, job: &JobDB, outcome: Outcome) -> Result<bool> {
    let applied = persist_terminal_job_update(
        state,
        &job.job_id,
        job.version,
        outcome.status.clone(),
        outcome.result.clone(),
        outcome.errors.clone(),
    )
    .await?;
    if !applied {
        warn!(
            "Job {} changed since version {}; not finishing it again",
            job.job_id, job.version
        );
        return Ok(false);
    }

    state
        .metrics
        .jobs_total
        .with_label_values(&[status_str(&outcome.status)])
        .inc();
    let age_secs = (Utc::now() - job.created_at).num_seconds().max(0) as f64;
    state.metrics.jobs_duration.observe(age_secs);

    if outcome.status == JobStatus::Completed
        && let JobType::PublishInbox {
            notify_catalog,
            notify_lta,
            inbox_id,
            ..
        } = &job.job_type
    {
        match inboxes_collection(&state.db_client, &state.config)
            .find_one(doc! { "_id": inbox_id })
            .await
        {
            Ok(Some(inbox)) => {
                let transfer_result = TransferResult {
                    success: true,
                    files_transferred: vec![],
                    files_failed: vec![],
                    total_bytes: outcome.total_bytes,
                    partial_cleanup_completed: true,
                };
                notify_catalog_and_lta(
                    state,
                    &job.job_id,
                    &inbox,
                    &transfer_result,
                    *notify_catalog,
                    *notify_lta,
                )
                .await;
            }
            Ok(None) => warn!("Inbox {} not found for notifications", inbox_id),
            Err(e) => error!(
                "Failed to fetch inbox {} for notifications: {}",
                inbox_id, e
            ),
        }
    }

    let files = outcome
        .result
        .as_ref()
        .map(|r| r.files_transferred)
        .unwrap_or(0);
    if forward_terminal_transition_with(
        state,
        job,
        &outcome.status,
        outcome.barbican_code,
        files,
        outcome.total_bytes,
    )
    .await
        == BarbicanSync::Settled
    {
        mark_barbican_synced(state, &job.job_id).await;
    }
    Ok(true)
}

/// Whether Barbican needs nothing more for a finished job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarbicanSync {
    /// Barbican accepted the transition, or definitely rejected it (404/409/
    /// 422: the inbox is not in progress under this job, nothing to heal).
    Settled,
    /// Transport error, 5xx, breaker open: retry later (self-heal).
    Retry,
}

/// Classify a Barbican transition result for [`BarbicanSync`].
pub fn barbican_sync<T>(result: &Result<T>) -> BarbicanSync {
    match result {
        Ok(_) => BarbicanSync::Settled,
        Err(
            AppError::InboxNotFound(_)
            | AppError::Conflict(_)
            | AppError::InvalidStateTransition(_),
        ) => BarbicanSync::Settled,
        Err(_) => BarbicanSync::Retry,
    }
}

/// Send Barbican the transition matching a terminal job status.
pub async fn forward_terminal_transition(
    state: &AppState,
    job: &JobDB,
    status: &JobStatus,
    files_transferred: usize,
    total_bytes: u64,
) -> BarbicanSync {
    // The self-heal path: recover a specific code from the job's errors.
    let code = job
        .errors
        .iter()
        .find_map(|e| forwarded_failure_code(&e.code));
    forward_terminal_transition_with(state, job, status, code, files_transferred, total_bytes).await
}

async fn forward_terminal_transition_with(
    state: &AppState,
    job: &JobDB,
    status: &JobStatus,
    code_override: Option<&'static str>,
    files_transferred: usize,
    total_bytes: u64,
) -> BarbicanSync {
    let reason = |op: &str| {
        let (code, message) = failure_reason(status, op);
        match code_override {
            Some(code) => (code.to_string(), format!("{op} job: {code}")),
            None => (code, message),
        }
    };
    let success = *status == JobStatus::Completed;
    let result = match &job.job_type {
        JobType::PublishInbox { inbox_id, .. } => {
            if success {
                let protected_path = inboxes_collection(&state.db_client, &state.config)
                    .find_one(doc! { "_id": inbox_id })
                    .await
                    .ok()
                    .flatten()
                    .map(|i| i.warehouse_path)
                    .unwrap_or_default();
                state
                    .barbican_client
                    .publish_complete(
                        inbox_id,
                        &job.job_id,
                        files_transferred as u64,
                        total_bytes,
                        &protected_path,
                    )
                    .await
            } else {
                let (code, message) = reason("publish");
                state
                    .barbican_client
                    .publish_failure(inbox_id, &job.job_id, &code, &message)
                    .await
            }
        }
        JobType::DeleteInbox { inbox_id, .. } => {
            if success {
                state
                    .barbican_client
                    .delete_complete(inbox_id, &job.job_id)
                    .await
            } else {
                let (code, message) = reason("delete");
                state
                    .barbican_client
                    .delete_failure(inbox_id, &job.job_id, &code, &message)
                    .await
            }
        }
    };
    match &result {
        Ok(_) => info!(
            "Forwarded terminal state {:?} of job {} to Barbican",
            status, job.job_id
        ),
        Err(e) => {
            error!(
                "Failed to forward terminal state of job {} to Barbican: {}",
                job.job_id, e
            );
            state.metrics.barbican_api_errors_total.inc();
        }
    }
    barbican_sync(&result)
}

/// Record that Barbican needs nothing more for this job, so the self-heal
/// step stops reading it.
pub async fn mark_barbican_synced(state: &AppState, job_id: &str) {
    // Only sets a marker field; cannot undo another write.
    if let Err(e) = jobs_collection(&state.db_client, &state.config)
        .update_one(
            doc! { "job_id": job_id },
            doc! { "$set": { "barbican_synced_at": Utc::now().to_rfc3339() } },
        )
        .await
    {
        warn!(
            "Failed to mark job {} as synced with Barbican: {}",
            job_id, e
        );
    }
}

/// Whether the shared storage shows that `job` succeeded, for when the
/// executor no longer knows the job. Citadel mounts the same storage
/// as the job pods at the same paths.
///
/// - **Publish**: the destination `{protected}/{warehouse_path}` exists.
///   With `atomic_transfer` (the default) it appears only at commit (rename
///   of a temporary directory; the path is unique per inbox and a non-empty
///   destination is refused). Without it, files are copied in place, so the
///   inbox must also be empty or gone (sources are removed after the copy).
/// - **Delete**: the inbox directory is gone.
pub async fn storage_shows_success(config: &CitadelConfig, job: &JobDB) -> bool {
    let inbox_dir = config.inbox_base_path.join(job.inbox_id.to_hex());
    match &job.job_type {
        JobType::DeleteInbox { .. } => !path_exists(&inbox_dir).await,
        JobType::PublishInbox {
            warehouse_path,
            destination,
            ..
        } => {
            let Ok(relative) = common::warehouse::relative_warehouse_path(warehouse_path) else {
                return false;
            };
            let Some(base) = config.destinations.get(destination) else {
                return false;
            };
            let destination = base.join(relative);
            if !path_exists(&destination).await {
                return false;
            }
            config.inbox.atomic_transfer || dir_missing_or_empty(&inbox_dir).await
        }
    }
}

async fn path_exists(path: &std::path::Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

async fn dir_missing_or_empty(path: &std::path::Path) -> bool {
    match tokio::fs::read_dir(path).await {
        Ok(mut entries) => matches!(entries.next_entry().await, Ok(None)),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Push an error onto a job's `errors` array (used for notification failures).
///
/// Deliberately **not** version-checked: it only
/// appends to `errors`, which cannot undo another writer's change, and no
/// job write replaces the whole document any more, so nothing erases the
/// entry. Bumping `version` here would only make concurrent versioned
/// writers fail for no reason.
pub(crate) async fn push_job_error(app_state: &AppState, job_id: &str, code: &str, message: &str) {
    let jobs_coll = jobs_collection(&app_state.db_client, &app_state.config);
    let now = Utc::now();
    if let Err(e) = jobs_coll
        .update_one(
            doc! { "job_id": job_id },
            doc! {
                "$push": {
                    "errors": {
                        "code": code,
                        "message": message,
                        "timestamp": now.to_rfc3339(),
                    }
                }
            },
        )
        .await
    {
        // Only log; notification errors must never fail the callback itself.
        warn!(
            "Failed to record notification error on job {}: {}",
            job_id, e
        );
    }
}

/// Notify catalog then LTA for a completed publish, recording (rather than
/// swallowing) failures. The `metrics.notify_errors_total{target}` counter is
/// incremented per failed target, and the failure is pushed onto the JobDB.
async fn notify_catalog_and_lta(
    app_state: &AppState,
    job_id: &str,
    inbox_doc: &common::InboxDB,
    transfer_result: &TransferResult,
    notify_catalog: bool,
    notify_lta: bool,
) {
    // Track catalog *success* (not just "was attempted") so LTA is skipped
    // when the catalog notification failed.
    let mut catalog_ok = true;

    if notify_catalog {
        match app_state
            .catalog_notifier
            .notify(inbox_doc, transfer_result)
            .await
        {
            Ok(()) => {
                info!("Catalog notification succeeded for job {}", job_id);
            }
            Err(e) => {
                catalog_ok = false;
                error!("Catalog notification failed for job {}: {}", job_id, e);
                app_state
                    .metrics
                    .notify_errors_total
                    .with_label_values(&["catalog"])
                    .inc();
                push_job_error(
                    app_state,
                    job_id,
                    "catalog_notify_failed",
                    &format!("{}", e),
                )
                .await;
            }
        }
    }

    // LTA only after catalog succeeds.
    if notify_lta && catalog_ok {
        match app_state
            .lta_notifier
            .notify(inbox_doc, transfer_result)
            .await
        {
            Ok(()) => {
                info!("LTA notification succeeded for job {}", job_id);
            }
            Err(e) => {
                error!("LTA notification failed for job {}: {}", job_id, e);
                app_state
                    .metrics
                    .notify_errors_total
                    .with_label_values(&["lta"])
                    .inc();
                push_job_error(app_state, job_id, "lta_notify_failed", &format!("{}", e)).await;
            }
        }
    }
}

/// Persist the terminal-state JobDB update with an optimistic-lock version
/// filter. Returns `Ok(true)` when a row was actually matched/updated,
/// `Ok(false)` when the job was concurrently modified (idempotent duplicate
/// callback), and `Err` on database failure.
async fn persist_terminal_job_update(
    app_state: &AppState,
    job_id: &str,
    version: u32,
    status: JobStatus,
    result: Option<crate::models::JobResult>,
    extra_errors: Vec<crate::models::JobError>,
) -> Result<bool> {
    let jobs_coll = jobs_collection(&app_state.db_client, &app_state.config);
    let now = Utc::now();

    let mut set = doc! {
        "status": status_str(&status),
        "updated_at": now.to_rfc3339(),
    };
    if let Some(result) = result {
        set.insert(
            "result",
            mongodb::bson::to_document(&result)
                .map_err(|e| AppError::DatabaseError(e.to_string()))?,
        );
    }

    let mut update = doc! { "$set": set, "$inc": { "version": 1 } };
    if !extra_errors.is_empty() {
        let errors_bson: Vec<mongodb::bson::Document> = extra_errors
            .into_iter()
            .filter_map(|e| mongodb::bson::to_document(&e).ok())
            .collect();
        if !errors_bson.is_empty() {
            update.insert("$push", doc! { "errors": { "$each": errors_bson } });
        }
    }

    let outcome = jobs_coll
        .update_one(doc! { "job_id": job_id, "version": version }, update)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to update job: {}", e)))?;

    Ok(outcome.matched_count > 0)
}

/// Derive the JSON status string from a [`JobStatus`] (mirrors serde's
/// `rename_all = "snake_case"` for the published field).
pub(crate) fn status_str(status: &JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::Completed => "completed",
        JobStatus::Failed => "failed",
        JobStatus::Cancelling => "cancelling",
        JobStatus::Cancelled => "cancelled",
        JobStatus::TimedOut => "timed_out",
    }
}

/// Error code on a cancelled job and on the Barbican `*_failure` it causes.
pub const CANCELLED_CODE: &str = "cancelled";

/// Barbican `*_failure` code and message for a terminal job status, per
/// operation (`publish` / `delete`).
/// Job error codes that Barbican receives as the inbox's failure code
/// (instead of the generic `{op}_failed`), as the `'static` constant.
///
/// `too_many_interruptions` and the take-ownership codes
/// (`storage::ownership::OWNERSHIP_FAILURE_CODES`): each tells the user
/// something they can act on.
pub fn forwarded_failure_code(code: &str) -> Option<&'static str> {
    [
        TOO_MANY_INTERRUPTIONS_CODE,
        crate::storage::transfer::MAX_TOTAL_BYTES_EXCEEDED_CODE,
        crate::storage::transfer::DECLARED_SIZE_EXCEEDED_CODE,
    ]
    .into_iter()
    .chain(crate::storage::ownership::OWNERSHIP_FAILURE_CODES)
    .find(|c| *c == code)
}

pub(crate) fn failure_reason(status: &JobStatus, op: &str) -> (String, String) {
    match status {
        JobStatus::Cancelled => (
            CANCELLED_CODE.to_string(),
            format!("{op} job was cancelled"),
        ),
        JobStatus::TimedOut => (format!("{op}_timed_out"), format!("{op} job timed out")),
        _ => (format!("{op}_failed"), format!("{op} job reported failure")),
    }
}
