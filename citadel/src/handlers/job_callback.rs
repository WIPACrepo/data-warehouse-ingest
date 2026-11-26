//! Job callback handler - receives completion notifications from job executors

use axum::{Extension, Json, extract::State, http::StatusCode};
use chrono::{DateTime, Utc};
use mongodb::bson::doc;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::AppState;
use crate::db::{NonceClaim, callback_nonces_collection, claim_nonce, jobs_collection};
use crate::error::{AppError, Result};
use crate::jobs::finish::{
    CANCELLED_CODE, INTERRUPTED_CODE, MAX_INTERRUPTIONS, Outcome, TOO_MANY_INTERRUPTIONS_CODE,
    finish_job, interruptions, push_job_error,
};
use crate::middleware::job_auth::JobCaller;
use crate::models::{JobError, JobStatus};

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
    /// `false`: published, but the inbox was not fully removed afterwards.
    /// Absent (older workers) means complete.
    #[serde(default = "complete")]
    pub cleanup_complete: bool,
    /// Why an unsuccessful run failed, when the worker knows (absent:
    /// generic `job_execution_failed`).
    #[serde(default)]
    pub error: Option<crate::jobs::types::WorkerFailure>,
}

fn complete() -> bool {
    true
}

/// Error code recorded on a completed job whose inbox was not fully removed.
pub const INBOX_CLEANUP_INCOMPLETE_CODE: &str = "inbox_cleanup_incomplete";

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

/// Record that the cluster stopped `job`'s pod (B16).
///
/// The job stays as it is (Kubernetes replaces the pod, which continues the
/// rerun-safe work). After [`MAX_INTERRUPTIONS`] the next interruption ends
/// it: the executor removes the Job (no more replacements) and the job is
/// finished `failed` with `too_many_interruptions`. If removing the Job
/// fails, the job is moved to `cancelling` instead; the poller retries the
/// removal and finishes it (the code is kept on the job's errors).
async fn record_interruption(app_state: &AppState, job: &crate::models::JobDB) {
    let count = interruptions(job) + 1;
    warn!(
        "Job {}: pod stopped by the cluster (interruption {} of {} allowed)",
        job.job_id, count, MAX_INTERRUPTIONS
    );
    push_job_error(
        app_state,
        &job.job_id,
        INTERRUPTED_CODE,
        &format!("Pod stopped by the cluster (interruption {count}); Kubernetes reruns it"),
    )
    .await;
    if count <= MAX_INTERRUPTIONS {
        return;
    }

    let message = format!("Interrupted {count} times; giving up");
    match app_state.executor.cancel(&job.job_id).await {
        Ok(()) => {
            let outcome = Outcome::ended(JobStatus::Failed, TOO_MANY_INTERRUPTIONS_CODE, message)
                .with_barbican_code(TOO_MANY_INTERRUPTIONS_CODE);
            if let Err(e) = finish_job(app_state, job, outcome).await {
                error!(
                    "Failed to finish job {} after interruptions: {}",
                    job.job_id, e
                );
            }
        }
        Err(e) => {
            error!(
                "Job {}: removing it after {} interruptions failed ({}); leaving it to the poller",
                job.job_id, count, e
            );
            push_job_error(
                app_state,
                &job.job_id,
                TOO_MANY_INTERRUPTIONS_CODE,
                &message,
            )
            .await;
            let now = Utc::now().to_rfc3339();
            let _ = jobs_collection(&app_state.db_client, &app_state.config)
                .update_one(
                    doc! { "job_id": &job.job_id, "version": job.version },
                    doc! {
                        "$set": { "status": "cancelling", "cancel_requested_at": &now, "updated_at": &now },
                        "$inc": { "version": 1 },
                    },
                )
                .await;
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

    let reported_total_bytes = request.result.as_ref().map(|r| r.total_bytes).unwrap_or(0);
    let failed = |status: JobStatus, code: &str, message: String| Outcome {
        status,
        result: None,
        errors: vec![JobError {
            code: code.to_string(),
            message,
            timestamp: event_time,
        }],
        total_bytes: reported_total_bytes,
        barbican_code: None,
    };

    // A failed run: the worker's own code when it sent one (e.g.
    // `foreign_owner`), else the generic one. Codes Barbican should see are
    // also used as the inbox's failure code.
    let worker_failure = |error: Option<crate::jobs::types::WorkerFailure>, bytes: u64| {
        let outcome = match error {
            Some(e) => failed(JobStatus::Failed, &e.code, e.message),
            None => failed(
                JobStatus::Failed,
                "job_execution_failed",
                format!("Job failed with {} bytes transferred", bytes),
            ),
        };
        match crate::jobs::finish::forwarded_failure_code(&outcome.errors[0].code) {
            Some(code) => outcome.with_barbican_code(code),
            None => outcome,
        }
    };

    // The pod stopped on SIGTERM without finishing (B16). Unless Citadel
    // asked for that (cancel), the cluster stopped it and Kubernetes starts a
    // replacement: not a final result.
    if request.status == "interrupted" && job.status != JobStatus::Cancelling {
        record_interruption(&app_state, &job).await;
        return Ok((
            StatusCode::OK,
            Json(JobCallbackResponse { acknowledged: true }),
        ));
    }

    // Determine the terminal outcome from the callback payload.
    let outcome = match request.status.as_str() {
        "completed" => match request.result {
            Some(result) if result.success => {
                let mut outcome = Outcome::completed(result.files_transferred, result.total_bytes);
                if !result.cleanup_complete {
                    // Still `completed` (the data is published); recorded so
                    // operators can remove what was left in the inbox.
                    let inbox_dir = app_state.config.inbox_base_path.join(job.inbox_id.to_hex());
                    warn!(
                        "Job {} published, but inbox {:?} was not fully removed",
                        job.job_id, inbox_dir
                    );
                    outcome.errors.push(JobError {
                        code: INBOX_CLEANUP_INCOMPLETE_CODE.to_string(),
                        message: format!(
                            "Published, but files were left in {}; remove them by hand",
                            inbox_dir.display()
                        ),
                        timestamp: event_time,
                    });
                }
                outcome
            }
            Some(result) => worker_failure(result.error, result.total_bytes),
            None => failed(
                JobStatus::Failed,
                "missing_result",
                "Callback completed without a result payload".to_string(),
            ),
        },
        "failed" => worker_failure(request.result.and_then(|r| r.error), reported_total_bytes),
        "timed_out" => Outcome {
            status: JobStatus::TimedOut,
            result: None,
            errors: Vec::new(),
            total_bytes: reported_total_bytes,
            barbican_code: None,
        },
        // Stopped by the cancel Citadel requested (B11).
        "interrupted" => failed(
            JobStatus::Cancelled,
            CANCELLED_CODE,
            "Job stopped after a cancel request".to_string(),
        ),
        other => {
            return Err(AppError::InternalError(format!(
                "Unknown callback status: {}",
                other
            )));
        }
    };

    // Version-checked write, metrics, notifications, Barbican (jobs::finish).
    // If the job changed since it was read, a newer callback or the poller
    // already finished it: acknowledge without forwarding again (P1.1).
    finish_job(&app_state, &job, outcome).await?;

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
