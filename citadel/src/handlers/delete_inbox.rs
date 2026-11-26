//! Delete inbox handler - starts inbox deletion job
//!
//! Validates the request, then runs the shared start sequence in
//! [`crate::handlers::job_start`]: job row → queue limit (D8, `429`) →
//! Barbican `delete/start` → executor submit, in a task that survives a
//! client disconnect (D-B1.3). Barbican's 404/409/422 are passed through.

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

pub async fn delete_inbox(
    State(app_state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(inbox_id): Path<String>,
) -> Result<(StatusCode, Json<JobStartedResponse>)> {
    // Check authorization
    if !claims.can_write("citadel") {
        return Err(AppError::Forbidden(
            "Insufficient permissions to delete inbox".to_string(),
        ));
    }

    let object_id =
        ObjectId::parse_str(&inbox_id).map_err(|_| AppError::InboxNotFound(inbox_id.clone()))?;

    // The inbox must exist (404 otherwise); read from the shared collection.
    let inbox = inboxes_collection(&app_state.db_client, &app_state.config)
        .find_one(doc! { "_id": object_id })
        .await
        .map_err(|e| {
            error!("Failed to get inbox from MongoDB: {}", e);
            AppError::DatabaseError(format!("Failed to query inbox: {}", e))
        })?
        .ok_or_else(|| AppError::InboxNotFound(inbox_id.clone()))?;

    // No `inbox_path` check (REVIEW.md rev. 2, B17): an inbox whose create
    // failed has none, and refusing it left the inbox `failed` for good.
    // Whether it may be deleted is Barbican's `delete/start` decision
    // (`Ready|Failed`), and the job removes `{inbox_base}/{inbox_id}`
    // whether or not it exists (`job_path_env`; a missing directory counts
    // as deleted).

    // Job row, quota, Barbican delete/start, executor submit (job_start.rs).
    let op = JobOp::Delete {
        owner_uid: inbox.owner.uid,
    };
    let (status, response) = start_job(app_state, op, object_id).await?;
    Ok((status, Json(response)))
}
