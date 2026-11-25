use axum::extract::{Json, Path, State};
use mongodb::bson::{doc, oid::ObjectId};
use std::sync::Arc;

use crate::AppState;
use common::{AppError, AppJson, InboxDB, InboxProgress, InboxStatus};
// Request bodies are the shared wire types (D-B1.5).
use common::api::{
    DeleteCompleteRequest, DeleteFailureRequest, DeleteProgressRequest, StartRequest,
};

use super::{StartReplay, apply_versioned_update, check_start_replay};

/// Start delete operation - transitions from Ready/Failed to Deleting
pub async fn delete_start(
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
    if check_start_replay(&inbox, InboxStatus::Deleting, &input.job_id)?
        == StartReplay::AlreadyStarted
    {
        return Ok(AppJson::new(inbox));
    }

    // Validate state transition - can only delete from Ready or Failed state
    if inbox.status != InboxStatus::Ready && inbox.status != InboxStatus::Failed {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot start delete from state {:?}",
            inbox.status
        )));
    }

    inbox.status = InboxStatus::Deleting;
    inbox.current_job_id = Some(input.job_id);
    inbox.updated_at = chrono::Utc::now();

    let update = doc! {
        "$set": {
            "status": "deleting",
            "current_job_id": inbox.current_job_id.clone(),
            "updated_at": super::stored_datetime(&inbox.updated_at),
            "version": inbox.version + 1,
        }
    };

    apply_versioned_update(&state.store, &id, inbox.version, &update).await?;

    Ok(AppJson::new(inbox))
}

/// Report delete progress - stays in Deleting state
pub async fn delete_progress(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
    Json(input): Json<DeleteProgressRequest>,
) -> Result<AppJson<InboxDB>, AppError> {
    let mut inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Validate state transition
    if inbox.status != InboxStatus::Deleting {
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
        transferred_bytes: 0,
        deleted_bytes: input.deleted_bytes,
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

/// Complete delete operation - transitions from Deleting to Deleted
pub async fn delete_complete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
    Json(input): Json<DeleteCompleteRequest>,
) -> Result<AppJson<InboxDB>, AppError> {
    let mut inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Validate state transition
    if inbox.status != InboxStatus::Deleting {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot complete delete from state {:?}",
            inbox.status
        )));
    }

    // Validate job_id matches
    if inbox.current_job_id.as_ref() != Some(&input.job_id) {
        return Err(AppError::ValidationError(
            "Job ID does not match current operation".to_string(),
        ));
    }

    inbox.status = InboxStatus::Deleted;
    inbox.current_job_id = None;
    inbox.progress = None;
    inbox.updated_at = chrono::Utc::now();

    let update = doc! {
        "$set": {
            "status": "deleted",
            "current_job_id": None::<String>,
            "progress": None::<mongodb::bson::Document>,
            "updated_at": super::stored_datetime(&inbox.updated_at),
            "version": inbox.version + 1,
        }
    };

    apply_versioned_update(&state.store, &id, inbox.version, &update).await?;

    Ok(AppJson::new(inbox))
}

/// Fail delete operation - transitions from Deleting to Failed
pub async fn delete_failure(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
    Json(input): Json<DeleteFailureRequest>,
) -> Result<AppJson<InboxDB>, AppError> {
    let mut inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Validate state transition
    if inbox.status != InboxStatus::Deleting {
        return Err(AppError::InvalidStateTransition(format!(
            "Cannot fail delete from state {:?}",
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
    let error = common::InboxError {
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
