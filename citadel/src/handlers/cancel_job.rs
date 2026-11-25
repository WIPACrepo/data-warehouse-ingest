//! Cancel job handler (`POST /api/v1/job/{job_id}/cancel`, admin only).
//!
//! A cancel is a **request** (REVIEW.md rev. 2, B11): the job moves to
//! `cancelling`, the executor is asked to stop it, and the response is
//! `202 Accepted`. The job's own callback decides the outcome; the
//! job-status poller finishes cancels that never report. See Citadel
//! architecture decision 17.

use axum::{
    Json,
    extract::{Extension, Path, State},
    http::StatusCode,
};
use serde::Serialize;
use tracing::{error, info};

use crate::AppState;
use common::Claims;

use crate::db::jobs_collection;
use crate::error::{AppError, Result};
use crate::handlers::job_start::{STALE_QUEUED_AFTER_SECS, is_stale_queued};
use crate::jobs::types::JobStatus;

#[derive(Debug, Serialize)]
pub struct CancelJobResponse {
    pub job_id: String,
    pub status: String,
}

pub async fn cancel_job(
    State(app_state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(job_id): Path<String>,
) -> Result<(StatusCode, Json<CancelJobResponse>)> {
    // Check authorization - admin role required for cancellation
    if !claims.is_admin("citadel") {
        return Err(AppError::Forbidden(
            "Insufficient permissions to cancel jobs".to_string(),
        ));
    }

    let jobs_coll = jobs_collection(&app_state.db_client, &app_state.config);

    // Find the job
    let job = jobs_coll
        .find_one(mongodb::bson::doc! { "job_id": &job_id })
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to query job: {}", e)))?
        .ok_or_else(|| AppError::JobNotFound(job_id.clone()))?;

    // A running job, or a `queued` one whose start sequence is stuck, can be
    // cancelled (REVIEW.md rev. 2, B11). Both executors stop a job by its
    // job id, so this also reaches a job that was submitted but never
    // recorded as `running`.
    match job.status {
        JobStatus::Running => {}
        JobStatus::Queued if is_stale_queued(job.created_at, chrono::Utc::now()) => {}
        JobStatus::Queued => {
            return Err(AppError::Conflict(format!(
                "Job {} is still being started; retry the cancel in a moment \
                 (a queued job can be cancelled once it is {} s old)",
                job_id, STALE_QUEUED_AFTER_SECS
            )));
        }
        JobStatus::Cancelling => {
            return Err(AppError::Conflict(format!(
                "Job {} is already being cancelled",
                job_id
            )));
        }
        JobStatus::Completed | JobStatus::Cancelled | JobStatus::Failed | JobStatus::TimedOut => {
            return Err(AppError::Conflict(format!(
                "Job {} cannot be cancelled in status {:?}",
                job_id, job.status
            )));
        }
    }

    // 1. Record the request: `cancelling` is a waiting state, not a final
    //    one. Version-conditional so a concurrent callback or poller write
    //    wins instead of being overwritten (P2.3).
    let now = chrono::Utc::now();
    let requested = jobs_coll
        .update_one(
            mongodb::bson::doc! { "job_id": &job_id, "version": job.version },
            mongodb::bson::doc! {
                "$set": {
                    "status": "cancelling",
                    "cancel_requested_at": now.to_rfc3339(),
                    "updated_at": now.to_rfc3339(),
                },
                "$inc": { "version": 1 },
            },
        )
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to update job status: {}", e)))?;
    if requested.matched_count == 0 {
        return Err(AppError::Conflict(format!(
            "Job {} changed while being cancelled; check its status and retry",
            job_id
        )));
    }

    // 2. Ask the executor to stop the work (Kubernetes: delete the Job and
    //    its pods; mock: SIGTERM). The job then reports its real outcome:
    //    `cancelled`, or `completed` if it had already committed. If it never
    //    reports, the poller finishes the cancel after
    //    CITADEL_JOB_CANCEL_GRACE_SECS and tells Barbican.
    if let Err(e) = app_state.executor.cancel(&job_id).await {
        error!(
            "Cancel of job {} requested, but stopping it failed: {}",
            job_id, e
        );
        return Err(AppError::BadGateway(format!(
            "Cancel of job {job_id} was recorded, but stopping it failed ({e}); \
             the job-status poller will retry"
        )));
    }
    info!("Cancel requested for job {} by {}", job_id, claims.sub);

    Ok((
        StatusCode::ACCEPTED,
        Json(CancelJobResponse {
            job_id,
            status: "cancelling".to_string(),
        }),
    ))
}
