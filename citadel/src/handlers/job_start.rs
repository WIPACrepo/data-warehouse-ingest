//! Shared start sequence for job-backed operations (publish, delete).
//!
//! `POST /api/v1/inbox/{id}/publish` and `.../delete` validate the request in
//! their own handlers, then call `start_job`, which:
//!
//! 1. inserts the `JobDB` row,
//! 2. enforces the per-type queue limit (D8) → `429`,
//! 3. calls Barbican `*/start` (`Ready → Publishing`, `Ready|Failed →
//!    Deleting`; Citadel owns this edge, D-B1.1),
//! 4. submits the job to the executor,
//! 5. records the executor id.
//!
//! # Disconnect safety (D-B1.3)
//!
//! When a client disconnects, hyper drops the handler future, which cancels
//! it at its current `.await`. Stopping between steps 3 and 4 would leave the
//! inbox `Publishing` with a job that never runs. `start_job` therefore runs
//! steps 1–5 in a spawned task (`run_detached`); dropping the `JoinHandle`
//! does not cancel the task, so the sequence always finishes.
//!
//! # Failure handling at `*/start`
//!
//! - **Definite rejection** (`is_definite_rejection`: Barbican answered
//!   404/409/422, or the request was never sent): the inbox did not move.
//!   Delete the job row (it must not count toward the quota) and return the
//!   error unchanged, so the caller sees Barbican's status.
//! - **Ambiguous failure** (transport error, timeout, 5xx after retries): the
//!   start may have committed. Keep the job row, and compensate
//!   (`*_failure` + job → `failed`). If the start never committed, Barbican
//!   rejects the `*_failure` (the inbox is not in progress under this job),
//!   which is harmless.

use axum::http::StatusCode;
use mongodb::bson::oid::ObjectId;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::error::{AppError, Result};
use crate::handlers::compensate::{Operation, codes, compensate};
use crate::handlers::publish_inbox::{count_in_flight_jobs, quota_exceeded, rollback_job};
use crate::jobs::types::JobType;
use crate::models::JobDB;
use common::api::JobStartedResponse;

/// A `queued` job older than this is stuck: the start sequence never
/// finished.
///
/// A healthy sequence takes seconds; its slowest step is Barbican `*/start`
/// at about 18 s worst case with the default Barbican client settings
/// (3 attempts × 5 s + backoff), plus the executor submit. Five minutes
/// leaves a wide margin. A job stays `queued` past this only if Citadel died
/// mid-sequence, or recording `running` failed after a successful submit.
/// Such jobs may be cancelled by an admin and are cancelled by the poller.
pub const STALE_QUEUED_AFTER_SECS: i64 = 300;

/// True when a `queued` job created at `created_at` is stuck (see
/// [`STALE_QUEUED_AFTER_SECS`]).
pub fn is_stale_queued(
    created_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    now - created_at >= chrono::Duration::seconds(STALE_QUEUED_AFTER_SECS)
}

/// The callback key of job `job_id`, derived from Citadel's callback secret
/// (`jobs::job_key`). Without a loaded secret no job could authenticate its
/// callbacks, so the job is not started.
async fn job_key(state: &AppState, job_id: &str) -> Result<String> {
    match state.callback_secret.read().await.as_deref() {
        Some(master) => Ok(crate::jobs::job_key::derive_job_key(master, job_id)),
        None => Err(AppError::ServiceUnavailable(
            "No callback secret loaded (CITADEL_JOB_CALLBACK_SECRET_FILE); jobs cannot be started"
                .to_string(),
        )),
    }
}

/// Run `fut` in its own task and wait for it.
///
/// The work runs to completion even if the caller's future is dropped (client
/// disconnect). A panic in the task becomes `500 InternalError`.
pub(crate) async fn run_detached<F, T>(fut: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    tokio::spawn(fut)
        .await
        .map_err(|e| AppError::InternalError(format!("start task failed: {e}")))?
}

/// True when a Barbican `*/start` error proves the transition did **not**
/// happen.
///
/// - `InboxNotFound` / `Conflict` / `InvalidStateTransition`: Barbican
///   answered 404 / 409 / 422.
/// - `ServiceUnavailable`: the circuit breaker is open or no service token
///   could be obtained, so nothing was sent.
///
/// Everything else (`BadGateway`: transport error, timeout, 5xx, unparsable
/// 2xx, other 4xx) is treated as ambiguous.
pub(crate) fn is_definite_rejection(e: &AppError) -> bool {
    matches!(
        e,
        AppError::InboxNotFound(_)
            | AppError::Conflict(_)
            | AppError::InvalidStateTransition(_)
            | AppError::ServiceUnavailable(_)
    )
}

/// Step 5: record that the executor accepted the job.
///
/// 1. `queued` → `running` + executor id, only if the job is still exactly
///    as inserted (`{job_id, version, status: queued}`), bumping `version`.
/// 2. Otherwise the job already moved on (a fast job's callback finished it,
///    or it was cancelled), and its status must not change. Only the
///    executor id is filled in, and only if still unset, which cannot undo
///    anyone's write.
///
/// This replaced a whole-document `replace_one` keyed by `job_id` alone,
/// which could put a `completed` job back to `running` and drop its result.
pub async fn record_running(
    jobs_coll: &mongodb::Collection<JobDB>,
    job: &JobDB,
    executor_id: &str,
) -> std::result::Result<(), mongodb::error::Error> {
    use mongodb::bson::doc;
    let now = chrono::Utc::now().to_rfc3339();
    let promoted = jobs_coll
        .update_one(
            doc! { "job_id": &job.job_id, "version": job.version, "status": "queued" },
            doc! {
                "$set": {
                    "status": "running",
                    "executor.executor_id": executor_id,
                    "updated_at": &now,
                },
                "$inc": { "version": 1 },
            },
        )
        .await?;
    if promoted.matched_count == 0 {
        jobs_coll
            .update_one(
                doc! { "job_id": &job.job_id, "executor.executor_id": null },
                doc! { "$set": { "executor.executor_id": executor_id } },
            )
            .await?;
    }
    Ok(())
}

/// Which job-backed operation to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JobOp {
    /// Publish to `warehouse_path`, already checked by
    /// `common::warehouse::relative_warehouse_path` in the handler.
    Publish {
        warehouse_path: String,
        /// The inbox owner's uid, recorded on the job for its
        /// take-ownership step (DESIGN_GOALS F11).
        owner_uid: u32,
        /// The inbox's declared size (`InboxDB.size`); `None` for `0`.
        declared_size: Option<u64>,
        /// The inbox's destination (`InboxDB.destination`).
        destination: String,
    },
    /// Delete the inbox owned by `owner_uid`.
    Delete { owner_uid: u32 },
}

impl JobOp {
    fn operation(&self) -> Operation {
        match self {
            JobOp::Publish { .. } => Operation::Publish,
            JobOp::Delete { .. } => Operation::Delete,
        }
    }

    /// `job_type.type` as stored in MongoDB (used by the quota count).
    fn type_tag(&self) -> &'static str {
        match self {
            JobOp::Publish { .. } => "publish_inbox",
            JobOp::Delete { .. } => "delete_inbox",
        }
    }

    /// Short name used in responses and logs.
    fn name(&self) -> &'static str {
        match self {
            JobOp::Publish { .. } => "publish",
            JobOp::Delete { .. } => "delete",
        }
    }

    fn job_type(&self, inbox_id: ObjectId) -> JobType {
        match self {
            JobOp::Publish {
                warehouse_path,
                owner_uid,
                declared_size,
                destination,
            } => JobType::PublishInbox {
                inbox_id,
                notify_catalog: true,
                notify_lta: true,
                warehouse_path: warehouse_path.clone(),
                owner_uid: Some(*owner_uid),
                declared_size: *declared_size,
                destination: destination.clone(),
            },
            JobOp::Delete { owner_uid } => JobType::DeleteInbox {
                inbox_id,
                owner_uid: Some(*owner_uid),
            },
        }
    }

    fn queue_limit(&self, state: &AppState) -> usize {
        match self {
            JobOp::Publish { .. } => state.config.queue_publish_rate_limit,
            JobOp::Delete { .. } => state.config.queue_delete_rate_limit,
        }
    }
}

/// Run the start sequence (module docs) in a detached task and return
/// `202 Accepted` with the job.
pub(crate) async fn start_job(
    state: AppState,
    op: JobOp,
    inbox_id: ObjectId,
) -> Result<(StatusCode, JobStartedResponse)> {
    run_detached(start_job_inner(state, op, inbox_id)).await
}

async fn start_job_inner(
    state: AppState,
    op: JobOp,
    inbox_id: ObjectId,
) -> Result<(StatusCode, JobStartedResponse)> {
    let job_id = Uuid::new_v4().to_string();
    let executor_type = state.config.job_executor.to_string();
    let job = JobDB::new(
        job_id.clone(),
        inbox_id,
        op.job_type(inbox_id),
        &executor_type,
    );

    // 1. Insert the job row.
    let jobs_coll = crate::db::jobs_collection(&state.db_client, &state.config);
    jobs_coll.insert_one(&job).await.map_err(|e| {
        error!("Failed to insert job into MongoDB: {}", e);
        AppError::DatabaseError(format!("Failed to create job: {}", e))
    })?;

    // 2. Queue limit, BEFORE any state change or submission (D8). The count
    // includes the row just inserted.
    let limit = op.queue_limit(&state);
    let in_flight = match count_in_flight_jobs(&state, op.type_tag()).await {
        Ok(n) => n,
        Err(e) => {
            rollback_job(&state, &job_id).await;
            return Err(e);
        }
    };
    if quota_exceeded(in_flight, limit) {
        rollback_job(&state, &job_id).await;
        warn!(
            "{} queue saturated ({} in-flight >= limit {}); rejecting job {}",
            op.name(),
            in_flight,
            limit,
            job_id
        );
        return Err(AppError::TooManyRequests(format!(
            "{} queue is saturated ({} in-flight jobs)",
            op.name(),
            in_flight
        )));
    }

    // 3. Barbican `*/start`: the only place the inbox enters
    // Publishing/Deleting (D-B1.1).
    let start_result = match op {
        JobOp::Publish { .. } => {
            state
                .barbican_client
                .publish_start(&inbox_id, &job_id)
                .await
        }
        JobOp::Delete { .. } => state.barbican_client.delete_start(&inbox_id, &job_id).await,
    };
    if let Err(e) = start_result {
        if is_definite_rejection(&e) {
            // The inbox never left its state: drop the job row so it does not
            // count toward the quota, and pass Barbican's status through.
            info!(
                "Barbican rejected {}_start for inbox {}: {}",
                op.name(),
                inbox_id,
                e
            );
            rollback_job(&state, &job_id).await;
        } else {
            // The start may have committed: compensate instead of
            // deleting the job.
            error!(
                "{}_start for inbox {} failed ambiguously; compensating: {}",
                op.name(),
                inbox_id,
                e
            );
            compensate(
                &state,
                op.operation(),
                &inbox_id,
                &job_id,
                codes::BARBICAN_ERROR,
                &e,
            )
            .await;
        }
        return Err(e);
    }

    // 4. Submit to the executor with the job's own callback key (architecture
    // decision 25). The job is not running if this fails, so it is safe to
    // compensate: inbox → failed via Barbican, job → failed.
    let submitted = match job_key(&state, &job.job_id).await {
        Ok(key) => state.executor.submit(&job, &key).await,
        Err(e) => Err(e),
    };
    let executor_id = match submitted {
        Ok(id) => id,
        Err(e) => {
            compensate(
                &state,
                op.operation(),
                &inbox_id,
                &job_id,
                codes::EXECUTOR_ERROR,
                &e,
            )
            .await;
            return Err(e);
        }
    };

    // 5. Record the executor info. The job is already running, so a failure
    // here must NOT compensate (that would mark a live transfer failed). Log
    // it and still report the job as accepted; its callback updates the job
    // by `job_id`, and the poller cancels it if it stays `queued`.
    if let Err(e) = record_running(&jobs_coll, &job, &executor_id).await {
        error!(
            "Job {} was submitted but recording its executor info failed: {}",
            job_id, e
        );
    }

    info!(
        "Created {} job {} for inbox {}",
        op.name(),
        job_id,
        inbox_id
    );

    Ok((
        StatusCode::ACCEPTED,
        JobStartedResponse {
            job_id,
            inbox_id: inbox_id.to_string(),
            status: "running".to_string(),
            job_type: op.name().to_string(),
            message: format!("{} job submitted", op.name()),
        },
    ))
}
