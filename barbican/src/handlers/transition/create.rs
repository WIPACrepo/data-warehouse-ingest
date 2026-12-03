use axum::extract::{Json, Path, State};
use mongodb::bson::{doc, oid::ObjectId};
use std::sync::Arc;

use crate::AppState;
use common::{AppError, AppJson, InboxDB, InboxError, InboxProgress, InboxStatus};
// Request bodies are the shared wire types (D-B1.5).
use common::api::{
    CreateCompleteRequest, CreateFailureRequest, StartRequest, TransferProgressRequest,
};

use super::{StartReplay, apply_versioned_update, check_start_replay};

/// Start inbox creation - transitions from Active to Creating
pub async fn create_start(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
    Json(input): Json<StartRequest>,
) -> Result<AppJson<InboxDB>, AppError> {
    let mut inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Same job_id replayed after its first attempt committed: return the
    // inbox unchanged (D-B1.4).
    if check_start_replay(&inbox, InboxStatus::Creating, &input.job_id)?
        == StartReplay::AlreadyStarted
    {
        return Ok(AppJson::new(inbox));
    }

    // Validate state transition
    if inbox.status != InboxStatus::Active {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot start creation from state {:?}",
            inbox.status
        )));
    }

    // Update inbox status
    inbox.status = InboxStatus::Creating;
    inbox.current_job_id = Some(input.job_id);
    inbox.updated_at = chrono::Utc::now();

    let update = doc! {
        "$set": {
            "status": "creating",
            "current_job_id": inbox.current_job_id.clone(),
            "updated_at": super::stored_datetime(&inbox.updated_at),
            "version": inbox.version + 1,
        }
    };

    apply_versioned_update(&state.store, &id, inbox.version, &update).await?;

    Ok(AppJson::new(inbox))
}

/// Report create progress - stays in Creating state
pub async fn create_progress(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
    Json(input): Json<TransferProgressRequest>,
) -> Result<AppJson<InboxDB>, AppError> {
    let mut inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Validate state transition
    if inbox.status != InboxStatus::Creating {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot report progress from state {:?}",
            inbox.status
        )));
    }

    // Validate job_id matches
    if inbox.current_job_id.as_ref() != Some(&input.job_id) {
        return Err(AppError::ValidationError(
            "Job ID does not match current operation".to_string(),
        ));
    }

    let now = chrono::Utc::now();
    let progress = InboxProgress {
        phase: input.phase,
        total_files: input.total_files,
        processed_files: input.processed_files,
        total_bytes: input.total_bytes,
        transferred_bytes: input.transferred_bytes,
        deleted_bytes: 0,
        updated_at: now,
    };

    inbox.progress = Some(progress.clone());
    inbox.updated_at = now;

    let progress_doc = super::progress_document(&progress)?;
    let update = doc! {
        "$set": {
            "progress": progress_doc,
            "updated_at": super::stored_datetime(&inbox.updated_at),
            "version": inbox.version + 1,
        }
    };

    apply_versioned_update(&state.store, &id, inbox.version, &update).await?;

    Ok(AppJson::new(inbox))
}

/// Complete inbox creation - transitions from Creating to Ready
pub async fn create_complete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
    Json(input): Json<CreateCompleteRequest>,
) -> Result<AppJson<InboxDB>, AppError> {
    let mut inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Validate state transition
    if inbox.status != InboxStatus::Creating {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot complete creation from state {:?}",
            inbox.status
        )));
    }

    // Validate job_id matches
    if inbox.current_job_id.as_ref() != Some(&input.job_id) {
        return Err(AppError::ValidationError(
            "Job ID does not match current operation".to_string(),
        ));
    }

    inbox.status = InboxStatus::Ready;
    inbox.inbox_path = Some(input.inbox_path);
    inbox.current_job_id = None;
    inbox.progress = None;
    inbox.updated_at = chrono::Utc::now();

    let update = doc! {
        "$set": {
            "status": "ready",
            "inbox_path": inbox.inbox_path.clone(),
            "current_job_id": None::<String>,
            "progress": None::<mongodb::bson::Document>,
            "updated_at": super::stored_datetime(&inbox.updated_at),
            "version": inbox.version + 1,
        }
    };

    apply_versioned_update(&state.store, &id, inbox.version, &update).await?;

    Ok(AppJson::new(inbox))
}

/// Fail inbox creation - transitions from Creating to Failed
pub async fn create_failure(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
    Json(input): Json<CreateFailureRequest>,
) -> Result<AppJson<InboxDB>, AppError> {
    let mut inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Validate state transition
    if inbox.status != InboxStatus::Creating {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot fail creation from state {:?}",
            inbox.status
        )));
    }

    // Validate job_id matches
    if inbox.current_job_id.as_ref() != Some(&input.job_id) {
        return Err(AppError::ValidationError(
            "Job ID does not match current operation".to_string(),
        ));
    }

    let now = chrono::Utc::now();
    let error = InboxError {
        code: input.error_code,
        message: input.error_message,
        job_id: input.job_id,
        occurred_at: now,
    };

    inbox.status = InboxStatus::Failed;
    inbox.error = Some(error.clone());
    inbox.current_job_id = None;
    inbox.progress = None;
    inbox.updated_at = now;

    let error_doc = super::error_document(&error)?;
    let update = doc! {
        "$set": {
            "status": "failed",
            "error": error_doc,
            "current_job_id": None::<String>,
            "progress": None::<mongodb::bson::Document>,
            "updated_at": super::stored_datetime(&inbox.updated_at),
            "version": inbox.version + 1,
        }
    };

    apply_versioned_update(&state.store, &id, inbox.version, &update).await?;

    Ok(AppJson::new(inbox))
}
