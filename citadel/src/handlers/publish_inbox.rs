//! Publish inbox handler - starts file transfer job
//!
//! Validates the request, then runs the shared start sequence in
//! [`crate::handlers::job_start`]: job row → queue limit (D8, `429`) →
//! Barbican `publish/start` → executor submit, in a task that survives a
//! client disconnect (D-B1.3). Barbican's 404/409/422 are passed through.
//!
//! Also hosts the queue helpers shared with delete ([`quota_exceeded`],
//! [`count_in_flight_jobs`], [`rollback_job`]).

use axum::{
    Json,
    extract::{Extension, Path, State},
    http::StatusCode,
};
use mongodb::bson::{doc, oid::ObjectId};
use tracing::error;

use crate::AppState;
use crate::db::inboxes_collection;
use crate::handlers::job_start::{JobOp, start_job};
use common::Claims;
use common::api::JobStartedResponse;

use crate::error::{AppError, Result};

/// Pure quota check: a submission is rejected when the in-flight count is
/// at/above the configured limit.
pub fn quota_exceeded(in_flight: u64, limit: usize) -> bool {
    in_flight >= limit as u64
}

/// Count of in-flight (`queued`/`running`/`cancelling`) jobs of a type.
///
/// The `JobType` enum is serialized as a tagged object (`{"type": ...}`), so
/// the canonical Mongo filter for a publish job is `{"job_type.type":
/// "publish_inbox"}`.
pub async fn count_in_flight_jobs(app_state: &AppState, job_type_str: &str) -> Result<u64> {
    let jobs_coll = crate::db::jobs_collection(&app_state.db_client, &app_state.config);
    let filter = doc! {
        "job_type.type": job_type_str,
        "status": {
            "$in": [
                "queued",
                "running",
                "cancelling",
            ],
        },
    };
    jobs_coll
        .count_documents(filter)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to count in-flight jobs: {}", e)))
}

/// Roll back a just-inserted JobDB row (quota rejection).
pub async fn rollback_job(app_state: &AppState, job_id: &str) {
    let jobs_coll = crate::db::jobs_collection(&app_state.db_client, &app_state.config);
    if let Err(e) = jobs_coll.delete_one(doc! { "job_id": job_id }).await {
        error!("Failed to roll back rejected job {}: {}", job_id, e);
    }
}

pub async fn publish_inbox(
    State(app_state): State<AppState>,
    // Unused, but required: without the auth layer this extractor fails
    // (500) instead of serving the request unauthenticated.
    Extension(_claims): Extension<Claims>,
    Path(inbox_id): Path<String>,
) -> Result<(StatusCode, Json<JobStartedResponse>)> {
    // Roles are checked by the router (`create_app`).
    let object_id =
        ObjectId::parse_str(&inbox_id).map_err(|_| AppError::InboxNotFound(inbox_id.clone()))?;

    // Get inbox metadata directly from MongoDB (shared collection, read-only for Citadel)
    let inboxes_coll = inboxes_collection(&app_state.db_client, &app_state.config);
    let inbox = inboxes_coll
        .find_one(doc! { "_id": object_id })
        .await
        .map_err(|e| {
            error!("Failed to get inbox from MongoDB: {}", e);
            AppError::DatabaseError(format!("Failed to query inbox: {}", e))
        })?
        .ok_or_else(|| AppError::InboxNotFound(inbox_id.clone()))?;

    // Validate inbox state - must have inbox_path to publish
    if inbox.inbox_path.is_none() {
        return Err(AppError::InvalidStateTransition(
            "Inbox must be created before publishing".to_string(),
        ));
    }

    // The destination is `{protected_base}/{warehouse_path}`. Reject a
    // path that is not a plain warehouse-relative path before creating a job:
    // the job would only fail later, leaving the inbox `failed`.
    common::warehouse::relative_warehouse_path(&inbox.warehouse_path)
        .map_err(AppError::InvalidPublishParameters)?;
    if !app_state
        .config
        .destinations
        .contains_key(&inbox.destination)
    {
        return Err(AppError::InvalidPublishParameters(format!(
            "unknown destination '{}'",
            inbox.destination
        )));
    }

    // Job row, quota, Barbican publish/start, executor submit (job_start.rs).
    let op = JobOp::Publish {
        warehouse_path: inbox.warehouse_path,
        owner_uid: inbox.owner.uid,
        // 0 means "not declared": only the global cap applies.
        declared_size: (inbox.size > 0).then_some(inbox.size),
        destination: inbox.destination,
    };
    let (status, response) = start_job(app_state, op, object_id).await?;
    Ok((status, Json(response)))
}
