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

/// Response body for inbox publish (202 Accepted)
#[derive(Debug, Serialize)]
pub struct PublishInboxResponse {
    pub inbox_id: String,
    /// Citadel's job id for the transfer (matches the inbox's
    /// `current_job_id`).
    pub job_id: String,
    pub status: String,
    pub message: String,
}

/// Handler to publish an inbox
///
/// Takes no request body. Runs read-only fast checks, then triggers Citadel
/// synchronously (D-B1.2, see `handlers/trigger.rs`). Citadel moves the inbox
/// `Ready → Publishing` through `publish/start`; Barbican does not write the
/// inbox here. Returns `202 Accepted` once the transfer job is submitted.
pub async fn publish_inbox(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
) -> Result<(StatusCode, Json<PublishInboxResponse>), AppError> {
    // Find the inbox first
    let inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Check if inbox is already publishing
    if matches!(inbox.status, InboxStatus::Publishing) {
        return Err(AppError::InboxAlreadyPublishing(
            "Inbox is already being published".to_string(),
        ));
    }

    // Check if inbox is in a terminal state
    if matches!(inbox.status, InboxStatus::Published | InboxStatus::Deleted) {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot publish inbox in state {:?}",
            inbox.status
        )));
    }

    // Must be Ready to publish
    if !matches!(inbox.status, InboxStatus::Ready) {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot publish inbox in state {:?}; must be Ready",
            inbox.status
        )));
    }

    // Validate publish parameters (warehouse_path must exist)
    if inbox.warehouse_path.is_empty() {
        return Err(AppError::InvalidPublishParameters(
            "Missing warehouse_path in inbox metadata".to_string(),
        ));
    }

    // Citadel performs the Ready -> Publishing transition (D-B1.1); the checks
    // above only avoid a round trip for requests that cannot succeed.
    let started = trigger_job(&state, TriggerOp::Publish, &id).await?;

    Ok((
        StatusCode::ACCEPTED,
        Json(PublishInboxResponse {
            inbox_id: id.to_hex(),
            job_id: started.job_id,
            status: "publishing".to_string(),
            message: "Inbox publish started".to_string(),
        }),
    ))
}
