//! Create inbox handler

use axum::{
    Json,
    extract::{Extension, Path, State},
    http::StatusCode,
};
use mongodb::bson::{doc, oid::ObjectId};

use tracing::{error, info};

use crate::AppState;
use crate::db::inboxes_collection;
use crate::error::{AppError, Result};
use crate::handlers::compensate::{Operation, codes, compensate};
use crate::handlers::job_start::{is_definite_rejection, run_detached};
use common::Claims;

// Request/response bodies are the shared wire types (D-B1.5).
use common::api::{CreateInboxRequest, CreateStartedResponse};

pub async fn create_inbox(
    State(state): State<AppState>,
    // Unused, but required: without the auth layer this extractor fails
    // (500) instead of serving the request unauthenticated.
    Extension(_claims): Extension<Claims>,
    Path(inbox_id): Path<String>,
    Json(params): Json<CreateInboxRequest>,
) -> Result<(StatusCode, Json<CreateStartedResponse>)> {
    // Roles are checked by the router (`create_app`).
    let object_id =
        ObjectId::parse_str(&inbox_id).map_err(|_| AppError::InboxNotFound(inbox_id.clone()))?;
    // Barbican's destination names must match ours (decision 28).
    if !state.config.destinations.contains_key(&params.destination) {
        return Err(AppError::ValidationError(format!(
            "unknown destination '{}'",
            params.destination
        )));
    }

    // Get inbox metadata directly from MongoDB (shared collection, read-only for Citadel)
    let inboxes_coll = inboxes_collection(&state.db_client, &state.config);
    let inbox = inboxes_coll
        .find_one(doc! { "_id": object_id })
        .await
        .map_err(|e| {
            error!("Failed to get inbox from MongoDB: {}", e);
            AppError::DatabaseError(format!("Failed to query inbox: {}", e))
        })?
        .ok_or_else(|| AppError::InboxNotFound(inbox_id.clone()))?;

    // Validate inbox state - should be Active with no inbox_path
    if inbox.inbox_path.is_some() {
        return Err(AppError::InvalidStateTransition(
            "Inbox already has a path assigned".to_string(),
        ));
    }

    // Barbican create/start → directory → create/complete, in a task that
    // survives a client disconnect (D-B1.3).
    run_detached(create_steps(state, object_id, inbox_id, inbox.owner)).await
}

/// The state-changing part of create. Runs detached; see `job_start.rs`.
async fn create_steps(
    state: AppState,
    object_id: ObjectId,
    inbox_id: String,
    owner: common::InboxOwner,
) -> Result<(StatusCode, Json<CreateStartedResponse>)> {
    // Create a job_id for tracking this create operation
    let job_id = uuid::Uuid::new_v4().to_string();

    // Signal start of creation to Barbican. A definite rejection means the
    // inbox never moved; an ambiguous failure may have committed, so move the
    // inbox out of `creating`.
    if let Err(e) = state
        .barbican_client
        .create_start(&object_id, &job_id)
        .await
    {
        error!("Failed to signal create start to Barbican: {}", e);
        if !is_definite_rejection(&e) {
            compensate(
                &state,
                Operation::Create,
                &object_id,
                &job_id,
                codes::BARBICAN_ERROR,
                &e,
            )
            .await;
        }
        return Err(e);
    }

    // Create the inbox directory and give it to the owner (F11). On
    // failure, move the inbox out of `creating` (compensate) and return the
    // original error.
    let inbox_path = match state.storage_manager.create_inbox(&object_id, &owner).await {
        Ok(path) => path,
        Err(e) => {
            compensate(
                &state,
                Operation::Create,
                &object_id,
                &job_id,
                codes::STORAGE_ERROR,
                &e,
            )
            .await;
            return Err(e);
        }
    };

    // Signal completion to Barbican. If that fails the directory stays
    // (creating it is idempotent, so a retried create reuses it) and the
    // inbox is moved to `failed`.
    if let Err(e) = state
        .barbican_client
        .create_complete(&object_id, &job_id, &inbox_path.to_string_lossy())
        .await
    {
        error!("Failed to signal create complete to Barbican: {}", e);
        compensate(
            &state,
            Operation::Create,
            &object_id,
            &job_id,
            codes::BARBICAN_ERROR,
            &e,
        )
        .await;
        return Err(e);
    }

    info!("Created inbox {} at path {:?}", inbox_id, inbox_path);

    Ok((
        StatusCode::CREATED,
        Json(CreateStartedResponse {
            inbox_id,
            inbox_path: inbox_path.to_string_lossy().to_string(),
            status: "ready".to_string(),
        }),
    ))
}
