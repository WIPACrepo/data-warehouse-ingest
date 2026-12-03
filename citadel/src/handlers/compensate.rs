//! Compensating actions when an operation fails *after* its Barbican
//! `*/start` transition succeeded.
//!
//! Without compensation the inbox stays `creating`/`publishing`/`deleting`
//! forever, and (for publish/delete) the job document stays `queued`, which
//! counts toward the in-flight quota (`count_in_flight_jobs`) forever.
//!
//! Compensation is **best-effort**: every step is logged, failures inside
//! compensation are never raised, and the caller always returns the
//! *original* error.
//!
//! It must only run when the job is known **not** to be running. After a
//! successful `executor.submit` the job may already be transferring, so a
//! later failure (e.g. updating the job document) is only logged and left to
//! the job-status poller to reconcile.

use chrono::Utc;
use mongodb::bson::{doc, oid::ObjectId};
use tracing::{error, warn};

use crate::AppState;
use crate::error::AppError;

/// Which operation is being compensated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Create,
    Publish,
    Delete,
}

/// Error codes sent to Barbican's `*/failure` and stored on the job.
pub mod codes {
    /// The inbox directory could not be created.
    pub const STORAGE_ERROR: &str = "storage_error";
    /// Barbican rejected or did not answer the completing transition.
    pub const BARBICAN_ERROR: &str = "barbican_error";
    /// The job could not be submitted to the executor.
    pub const EXECUTOR_ERROR: &str = "executor_error";
}

/// Move the inbox to `failed` via Barbican and, for publish/delete, mark the
/// job document `failed` so it leaves the in-flight quota.
pub async fn compensate(
    state: &AppState,
    op: Operation,
    inbox_id: &ObjectId,
    job_id: &str,
    code: &str,
    original: &AppError,
) {
    let message = original.to_string();
    warn!(
        ?op,
        %inbox_id,
        job_id,
        code,
        "Compensating failed operation: {}",
        message
    );
    // Barbican stores this as the user-visible inbox error: no internal
    // detail (database/Kubernetes errors, upstream bodies), only what to
    // quote to an operator. The job document keeps the detail.
    let what = match op {
        Operation::Create => "create",
        Operation::Publish => "publish",
        Operation::Delete => "delete",
    };
    let user_message = format!(
        "The {what} could not be started ({code}); operators can find the details under job {job_id}"
    );

    let barbican = &state.barbican_client;
    let result = match op {
        Operation::Create => {
            barbican
                .create_failure(inbox_id, job_id, code, &user_message)
                .await
        }
        Operation::Publish => {
            barbican
                .publish_failure(inbox_id, job_id, code, &user_message)
                .await
        }
        Operation::Delete => {
            barbican
                .delete_failure(inbox_id, job_id, code, &user_message)
                .await
        }
    };
    if let Err(e) = result {
        error!(
            ?op,
            %inbox_id,
            job_id,
            "Compensation: Barbican *_failure call failed (inbox may stay in progress): {}",
            e
        );
    }

    if matches!(op, Operation::Publish | Operation::Delete) {
        mark_job_failed(state, job_id, code, &message).await;
    }
}

/// Set the job document to `failed` with an error entry (best-effort).
/// Mark the job `failed`: only while it is still
/// `queued`/`running`, so a final state is never overwritten, and with
/// `$inc version` so a writer holding the old version cannot overwrite
/// `failed` afterwards.
async fn mark_job_failed(state: &AppState, job_id: &str, code: &str, message: &str) {
    let jobs = crate::db::jobs_collection(&state.db_client, &state.config);
    let now = Utc::now();
    let filter = doc! { "job_id": job_id, "status": { "$in": ["queued", "running"] } };
    let update = doc! {
        "$set": { "status": "failed", "updated_at": now.to_rfc3339() },
        "$inc": { "version": 1 },
        "$push": { "errors": { "code": code, "message": message, "timestamp": now.to_rfc3339() } },
    };
    match jobs.update_one(filter, update).await {
        Ok(r) if r.matched_count == 0 => {
            warn!(
                job_id,
                "Compensation: job already left queued/running; not marked failed"
            );
        }
        Ok(_) => {}
        Err(e) => error!(
            job_id,
            "Compensation: failed to mark job failed (it may count toward the quota): {}", e
        ),
    }
}
