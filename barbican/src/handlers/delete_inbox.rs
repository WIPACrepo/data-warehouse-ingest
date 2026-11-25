use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use mongodb::bson::{doc, oid::ObjectId};
use serde::Serialize;
use std::sync::Arc;

use crate::AppState;
use crate::handlers::trigger::{TriggerOp, trigger_job};
use common::{AppError, InboxStatus};

/// Response body for inbox deletion (202 Accepted)
#[derive(Debug, Serialize)]
pub struct DeleteInboxResponse {
    pub inbox_id: String,
    /// Citadel's job id for the deletion (matches the inbox's
    /// `current_job_id`).
    pub job_id: String,
    pub status: String,
    pub message: String,
}

/// Handler to delete an inbox by ID (soft delete)
///
/// Runs a read-only fast check, then triggers Citadel synchronously
/// (D-B1.2, see `handlers/trigger.rs`). Citadel moves the inbox
/// `Ready|Failed → Deleting` through `delete/start`; Barbican does not write
/// the inbox here. Returns `202 Accepted` once the delete job is submitted.
pub async fn delete_inbox(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
) -> Result<(StatusCode, Json<DeleteInboxResponse>), AppError> {
    // Find the inbox first
    let inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Check if inbox can be deleted (only from Ready or Failed states)
    if !matches!(inbox.status, InboxStatus::Ready | InboxStatus::Failed) {
        return Err(AppError::InboxNotDeletable(format!(
            "Inbox cannot be deleted from state {:?}",
            inbox.status
        )));
    }

    // Citadel performs the -> Deleting transition (D-B1.1); the check above
    // only avoids a round trip for requests that cannot succeed.
    let started = trigger_job(&state, TriggerOp::Delete, &id).await?;

    Ok((
        StatusCode::ACCEPTED,
        Json(DeleteInboxResponse {
            inbox_id: id.to_hex(),
            job_id: started.job_id,
            status: "deleting".to_string(),
            message: "Inbox deletion started".to_string(),
        }),
    ))
}
