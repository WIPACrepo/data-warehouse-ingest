//! Job callback handler - receives completion notifications from job executors

use axum::{Extension, Json, extract::State, http::StatusCode};
use chrono::{DateTime, Utc};
use mongodb::bson::doc;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::AppState;
use crate::db::{
    NonceClaim, callback_nonces_collection, claim_nonce, inboxes_collection, jobs_collection,
};
use crate::error::{AppError, Result};
use crate::jobs::types::JobType;
use crate::middleware::job_auth::JobCaller;
use crate::models::{JobStatus, TransferResult};

/// Timestamp acceptance window (seconds): a callback timestamp older than
/// this is rejected, and its nonce expires this long after the timestamp
/// ([`nonce_expiry`]). Expired nonces are reusable; the TTL index on
/// `callback_nonces.expires_at` removes them.
pub const NONCE_TTL_SECS: i64 = 300;
/// Clock-skew tolerance for callback timestamps (seconds).
pub const TIMESTAMP_SKEW_SECS: i64 = 60;

#[derive(Debug, Deserialize)]
pub struct JobCallbackRequest {
    pub job_id: String,
    pub status: String,
    /// Required for `citadel-job` (secret path); optional for an admin JWT.
    #[serde(default)]
    pub timestamp: Option<DateTime<Utc>>,
    /// Required for `citadel-job` (secret path); optional for an admin JWT.
    #[serde(default)]
    pub nonce: Option<String>,
    pub result: Option<CallbackResult>,
}

#[derive(Debug, Deserialize)]
pub struct CallbackResult {
    pub success: bool,
    pub files_transferred: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct JobCallbackResponse {
    pub acknowledged: bool,
}

/// Validate callback timestamp (must be within 5 minutes)
fn validate_timestamp(timestamp: DateTime<Utc>) -> bool {
    let now = Utc::now();
    let age = now.signed_duration_since(timestamp);
    age.num_seconds() < NONCE_TTL_SECS && age.num_seconds() > -TIMESTAMP_SKEW_SECS
}

/// When a nonce may be reused: `timestamp + NONCE_TTL_SECS`, the moment its
/// request's timestamp stops being accepted by `validate_timestamp`.
///
/// It used to be "receipt + 300 s". A request stamped up to
/// `TIMESTAMP_SKEW_SECS` in the future then stayed acceptable for up to 60 s
/// after its nonce expired, so it could be replayed in that window
/// (REVIEW.md rev. 2, B9).
pub fn nonce_expiry(timestamp: DateTime<Utc>) -> DateTime<Utc> {
    timestamp + chrono::Duration::seconds(NONCE_TTL_SECS)
}

/// Record the nonce atomically, rejecting a live duplicate as a replay
/// (`db::claim_nonce`).
async fn validate_and_store_nonce(
    app_state: &AppState,
    nonce: &str,
    timestamp: DateTime<Utc>,
) -> Result<()> {
    let nonces_coll = callback_nonces_collection(&app_state.db_client, &app_state.config);
    match claim_nonce(&nonces_coll, nonce, nonce_expiry(timestamp), Utc::now())
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to record nonce: {}", e)))?
    {
        NonceClaim::Claimed => Ok(()),
        NonceClaim::Reused => Err(AppError::CallbackNonceReused),
    }
}

/// Authenticate a job-route request according to who the middleware says is
/// calling (see `middleware::job_auth`).
///
/// - [`JobCaller::Admin`]: already authenticated by a JWT with Citadel
///   `admin`; no secret/timestamp/nonce needed.
/// - [`JobCaller::Job`]: `timestamp` and `nonce` are mandatory, then the
///   shared secret + timestamp + nonce check runs.
pub(crate) async fn authenticate_job_caller(
    app_state: &AppState,
    caller: &JobCaller,
    headers: &axum::http::HeaderMap,
    timestamp: Option<DateTime<Utc>>,
    nonce: Option<&str>,
) -> Result<()> {
    match caller {
        JobCaller::Admin { .. } => Ok(()),
        JobCaller::Job => {
            let (Some(timestamp), Some(nonce)) = (timestamp, nonce) else {
                app_state.metrics.callback_errors_total.inc();
                return Err(AppError::AuthError(
                    "Requests without a Bearer token must include timestamp and nonce".to_string(),
                ));
            };
            validate_callback_credentials(app_state, headers, timestamp, nonce).await
        }
    }
}

/// Validate the shared callback credentials (timestamp + secret + nonce).
///
/// Reused by both the job callback and the job-progress endpoint so
/// `citadel-job` has exactly one trust edge (D9).
pub(crate) async fn validate_callback_credentials(
    app_state: &AppState,
    headers: &axum::http::HeaderMap,
    timestamp: DateTime<Utc>,
    nonce: &str,
) -> Result<()> {
    // Check timestamp
    if !validate_timestamp(timestamp) {
        return Err(AppError::CallbackTimestampExpired);
    }

    // Validate callback secret (X-Callback-Secret header, constant-time compare)
    validate_callback_secret(app_state, headers).await?;

    // Check nonce
    validate_and_store_nonce(app_state, nonce, timestamp).await?;

    Ok(())
}

/// Constant-time byte comparison to prevent timing side channels when
/// validating the shared callback secret.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Validate the callback secret from the X-Callback-Secret header.
///
/// - Secret configured + header present: constant-time comparison; mismatch
///   is rejected with [`AppError::InvalidCallbackSecret`].
/// - Secret configured + header missing: rejected.
/// - No secret loaded: rejected with `503` (REVIEW.md rev. 2, B8). This
///   used to let every request through, so anyone who could reach Citadel
///   could complete or fail any job. `main` refuses to start without a
///   secret; this guards states built in code.
async fn validate_callback_secret(
    app_state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<()> {
    let configured_secret = app_state.callback_secret.read().await.clone();

    match configured_secret {
        Some(configured) => {
            let provided = headers
                .get("X-Callback-Secret")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string());

            match provided {
                Some(value) if ct_eq(value.as_bytes(), configured.as_bytes()) => Ok(()),
                _ => {
                    warn!("Callback rejected: missing or invalid X-Callback-Secret");
                    app_state.metrics.callback_errors_total.inc();
                    Err(AppError::InvalidCallbackSecret)
                }
            }
        }
        None => {
            error!("Callback rejected: no callback secret is loaded");
            app_state.metrics.callback_errors_total.inc();
            Err(AppError::ServiceUnavailable(
                "Job callbacks are disabled: Citadel has no callback secret loaded \
                 (CITADEL_JOB_CALLBACK_SECRET_FILE). Operators can still use an admin JWT."
                    .to_string(),
            ))
        }
    }
}

/// Push an error onto a job's `errors` array (used for notification failures).
///
/// Deliberately **not** version-checked (REVIEW.md rev. 2, B14): it only
/// appends to `errors`, which cannot undo another writer's change, and no
/// job write replaces the whole document any more, so nothing erases the
/// entry. Bumping `version` here would only make concurrent versioned
/// writers fail for no reason.
async fn push_job_error(app_state: &AppState, job_id: &str, code: &str, message: &str) {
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
fn status_str(status: &JobStatus) -> &'static str {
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

/// Error code on a cancelled job and on the Barbican `*_failure` it causes
/// (REVIEW.md rev. 2, B11).
pub const CANCELLED_CODE: &str = "cancelled";

/// Barbican `*_failure` code and message for a terminal job status, per
/// operation (`publish` / `delete`).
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

/// Forward a terminal job result to Barbican so the inbox reaches its
/// terminal state. Errors are logged + metered but never fail the callback.
async fn forward_terminal_transition(
    app_state: &AppState,
    job_id: &str,
    job_type: &JobType,
    status: &JobStatus,
    files_transferred: usize,
    total_bytes: u64,
) {
    let success = *status == JobStatus::Completed;
    match job_type {
        JobType::PublishInbox { inbox_id, .. } => {
            let inbox_id = *inbox_id;
            let result = if success {
                // Reuse the inbox doc fetch for notifications to derive the
                // protected path (Barbican ignores the field per D11).
                let protected_path = inboxes_collection(&app_state.db_client, &app_state.config)
                    .find_one(doc! { "_id": inbox_id })
                    .await
                    .ok()
                    .flatten()
                    .map(|i| i.warehouse_path)
                    .unwrap_or_default();

                app_state
                    .barbican_client
                    .publish_complete(
                        &inbox_id,
                        job_id,
                        files_transferred as u64,
                        total_bytes,
                        &protected_path,
                    )
                    .await
            } else {
                let (code, message) = failure_reason(status, "publish");
                app_state
                    .barbican_client
                    .publish_failure(&inbox_id, job_id, &code, &message)
                    .await
            };
            match result {
                Ok(_) => {
                    info!(
                        "Forwarded terminal publish state for job {} to Barbican",
                        job_id
                    );
                }
                Err(e) => {
                    error!(
                        "Failed to forward terminal publish state for job {} to Barbican: {}",
                        job_id, e
                    );
                    app_state.metrics.barbican_api_errors_total.inc();
                }
            }
        }
        JobType::DeleteInbox { inbox_id } => {
            let inbox_id = *inbox_id;
            let result = if success {
                app_state
                    .barbican_client
                    .delete_complete(&inbox_id, job_id)
                    .await
            } else {
                let (code, message) = failure_reason(status, "delete");
                app_state
                    .barbican_client
                    .delete_failure(&inbox_id, job_id, &code, &message)
                    .await
            };
            match result {
                Ok(_) => {
                    info!(
                        "Forwarded terminal delete state for job {} to Barbican",
                        job_id
                    );
                }
                Err(e) => {
                    error!(
                        "Failed to forward terminal delete state for job {} to Barbican: {}",
                        job_id, e
                    );
                    app_state.metrics.barbican_api_errors_total.inc();
                }
            }
        }
    }
}

pub async fn job_callback(
    State(app_state): State<AppState>,
    Extension(caller): Extension<JobCaller>,
    headers: axum::http::HeaderMap,
    Json(request): Json<JobCallbackRequest>,
) -> Result<(StatusCode, Json<JobCallbackResponse>)> {
    // Authenticate the callback (admin JWT, or secret + timestamp + nonce)
    authenticate_job_caller(
        &app_state,
        &caller,
        &headers,
        request.timestamp,
        request.nonce.as_deref(),
    )
    .await?;
    if let JobCaller::Admin { subject } = &caller {
        info!(
            "Job callback for {} submitted by admin {} (status {})",
            request.job_id, subject, request.status
        );
    }
    // Event time for error records: the worker's timestamp, or now for admins.
    let event_time = request.timestamp.unwrap_or_else(Utc::now);

    let jobs_coll = jobs_collection(&app_state.db_client, &app_state.config);

    // Find the job
    let job = jobs_coll
        .find_one(doc! { "job_id": &request.job_id })
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to find job: {}", e)))?
        .ok_or_else(|| AppError::JobNotFound(request.job_id.clone()))?;

    // Check if job is already completed
    if matches!(
        job.status,
        JobStatus::Completed | JobStatus::Cancelled | JobStatus::Failed | JobStatus::TimedOut
    ) {
        warn!(
            "Callback received for already completed job {}",
            request.job_id
        );
        return Ok((
            StatusCode::OK,
            Json(JobCallbackResponse { acknowledged: true }),
        ));
    }

    // Note: `job` borrows nothing across await points except via owned clones
    // after this point. We read fields we need up-front.
    let read_version = job.version;
    let job_type = job.job_type.clone();
    let job_id = job.job_id.clone();
    let job_created_at = job.created_at;
    // Capture before `request.result` is consumed by the match below.
    let reported_total_bytes = request.result.as_ref().map(|r| r.total_bytes).unwrap_or(0);

    // Determine the terminal state + result from the callback payload.
    let (terminal_status, terminal_result, extra_errors) = match request.status.as_str() {
        "completed" => {
            if let Some(result) = request.result {
                if result.success {
                    (
                        JobStatus::Completed,
                        Some(crate::models::JobResult {
                            success: true,
                            files_transferred: result.files_transferred,
                            total_bytes: result.total_bytes,
                            completed_at: Utc::now(),
                        }),
                        Vec::new(),
                    )
                } else {
                    (
                        JobStatus::Failed,
                        None,
                        vec![crate::models::JobError {
                            code: "job_execution_failed".to_string(),
                            message: format!(
                                "Job failed with {} bytes transferred",
                                result.total_bytes
                            ),
                            timestamp: event_time,
                        }],
                    )
                }
            } else {
                (
                    JobStatus::Failed,
                    None,
                    vec![crate::models::JobError {
                        code: "missing_result".to_string(),
                        message: "Callback completed without a result payload".to_string(),
                        timestamp: event_time,
                    }],
                )
            }
        }
        "failed" => {
            let bytes = request.result.as_ref().map(|r| r.total_bytes).unwrap_or(0);
            (
                JobStatus::Failed,
                None,
                vec![crate::models::JobError {
                    code: "job_execution_failed".to_string(),
                    message: format!("Job failed with {} bytes transferred", bytes),
                    timestamp: event_time,
                }],
            )
        }
        "timed_out" => (JobStatus::TimedOut, None, Vec::new()),
        // The job stopped on SIGTERM (B11). Citadel asked for that only if
        // the job is `cancelling`; otherwise something else killed the pod
        // (e.g. a node drain), which is a failure.
        "cancelled" if job.status == JobStatus::Cancelling => (
            JobStatus::Cancelled,
            None,
            vec![crate::models::JobError {
                code: CANCELLED_CODE.to_string(),
                message: "Job stopped after a cancel request".to_string(),
                timestamp: event_time,
            }],
        ),
        "cancelled" => (
            JobStatus::Failed,
            None,
            vec![crate::models::JobError {
                code: "job_terminated".to_string(),
                message: "Job was stopped by SIGTERM without a cancel request".to_string(),
                timestamp: event_time,
            }],
        ),
        other => {
            return Err(AppError::InternalError(format!(
                "Unknown callback status: {}",
                other
            )));
        }
    };

    // Capture the values needed for metrics / Barbican forwarding.
    let files_transferred = terminal_result
        .as_ref()
        .map(|r| r.files_transferred)
        .unwrap_or(0);
    let terminal_success = matches!(terminal_status, JobStatus::Completed); // ------------------------------------------------------------------
    // (a) Persist the terminal JobDB write FIRST (optimistic-locked so a
    //     delayed/stale callback cannot overwrite a newer version — P2.3).
    // ------------------------------------------------------------------
    let matched = persist_terminal_job_update(
        &app_state,
        &job_id,
        read_version,
        terminal_status.clone(),
        terminal_result,
        extra_errors,
    )
    .await?;

    if !matched {
        // Concurrent modification: a newer callback/poller already finalized
        // this job. Treat as idempotent ack (do NOT forward to Barbican
        // again — would self-inflict 409s per P1.1).
        warn!(
            "Callback for job {} did not match version {}; job was updated concurrently",
            job_id, read_version
        );
        return Ok((
            StatusCode::OK,
            Json(JobCallbackResponse { acknowledged: true }),
        ));
    }

    // ------------------------------------------------------------------
    // (b) Metrics: terminal job counter + duration (P4.4).
    // ------------------------------------------------------------------
    app_state
        .metrics
        .jobs_total
        .with_label_values(&[status_str(&terminal_status)])
        .inc();
    let age_secs = (Utc::now() - job_created_at).num_seconds().max(0) as f64;
    app_state.metrics.jobs_duration.observe(age_secs);

    // (c) Notify catalog/LTA for successful publishes.
    if terminal_success
        && let JobType::PublishInbox {
            notify_catalog,
            notify_lta,
            inbox_id,
            ..
        } = &job_type
    {
        let inbox = inboxes_collection(&app_state.db_client, &app_state.config)
            .find_one(doc! { "_id": inbox_id })
            .await
            .map_err(|e| {
                error!("Failed to fetch inbox for notification: {}", e);
                AppError::DatabaseError(format!("Failed to fetch inbox: {}", e))
            })?;

        if let Some(ref inbox_doc) = inbox {
            let transfer_result = TransferResult {
                success: true,
                files_transferred: vec![],
                files_failed: vec![],
                total_bytes: reported_total_bytes,
                partial_cleanup_completed: true,
            };
            notify_catalog_and_lta(
                &app_state,
                &job_id,
                inbox_doc,
                &transfer_result,
                *notify_catalog,
                *notify_lta,
            )
            .await;
        } else {
            warn!("Inbox {} not found for notifications", inbox_id);
        }
    }

    // (d) Forward the terminal state to Barbican (P1.2, D1). Non-fatal.
    forward_terminal_transition(
        &app_state,
        &job_id,
        &job_type,
        &terminal_status,
        files_transferred,
        reported_total_bytes,
    )
    .await;

    info!(
        "Processed callback for job {}: {}",
        request.job_id, request.status
    );

    Ok((
        StatusCode::OK,
        Json(JobCallbackResponse { acknowledged: true }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B9: a nonce must outlive every moment its timestamp is accepted, even
    /// for a timestamp at the edge of the allowed future skew.
    #[test]
    fn test_nonce_outlives_timestamp_acceptance() {
        let now = Utc::now();
        let ahead = now + chrono::Duration::seconds(TIMESTAMP_SKEW_SECS - 1);
        assert!(validate_timestamp(ahead));
        let expiry = nonce_expiry(ahead);
        // The last moment `ahead` is still accepted is just before
        // `ahead + NONCE_TTL_SECS`; the nonce lives until then.
        assert_eq!(expiry, ahead + chrono::Duration::seconds(NONCE_TTL_SECS));
        // Under the old rule (receipt + 300 s) it expired 59 s too early.
        let old_expiry = now + chrono::Duration::seconds(NONCE_TTL_SECS);
        assert!(expiry > old_expiry);
    }

    /// B9: nonce dates serialize as BSON dates, which TTL indexes require.
    #[test]
    fn test_nonce_dates_serialize_as_bson_dates() {
        let doc = mongodb::bson::to_document(&crate::models::CallbackNonceDB::new(
            "n".to_string(),
            Utc::now(),
        ))
        .unwrap();
        for field in ["created_at", "expires_at"] {
            assert!(
                matches!(doc.get(field), Some(mongodb::bson::Bson::DateTime(_))),
                "{field}: {doc:?}"
            );
        }
    }
}
