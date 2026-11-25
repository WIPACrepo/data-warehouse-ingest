pub mod create;
pub mod delete;
pub mod publish;

pub use create::{create_complete, create_failure, create_progress, create_start};
pub use delete::{delete_complete, delete_failure, delete_progress, delete_start};
pub use publish::{publish_complete, publish_failure, publish_progress, publish_start};

use common::{AppError, InboxError, InboxStatus, InboxStore};
use mongodb::bson::{Document, doc, oid::ObjectId};
use std::sync::Arc;

/// Encode a timestamp exactly as `InboxDB`'s serde does when the whole
/// document is written, for use in a `$set`.
///
/// `InboxDB`'s chrono fields use plain serde, so they are stored as RFC 3339
/// **strings**. Writing a native BSON date (`bson::DateTime`) into one of
/// them makes every later read of that inbox fail ("invalid type: map,
/// expected an RFC 3339 formatted date and time string"). Going through
/// `to_bson` keeps partial updates and full inserts in the same format.
pub(crate) fn stored_datetime(dt: &chrono::DateTime<chrono::Utc>) -> mongodb::bson::Bson {
    mongodb::bson::to_bson(dt).expect("a chrono DateTime always serializes")
}

/// The progress sub-document to store, or `400 validation_error` if it
/// cannot be stored (REVIEW.md rev. 2, B21).
///
/// The counters are `u64` but BSON integers are signed 64-bit, so a counter
/// above `i64::MAX` cannot be encoded. This used to `unwrap()` and panic the
/// handler on such a request body.
pub(crate) fn progress_document(progress: &common::InboxProgress) -> Result<Document, AppError> {
    mongodb::bson::to_document(progress).map_err(|_| {
        AppError::ValidationError(format!(
            "progress counters must not exceed {} (got total_files={}, processed_files={}, \
             total_bytes={}, transferred_bytes={}, deleted_bytes={})",
            i64::MAX,
            progress.total_files,
            progress.processed_files,
            progress.total_bytes,
            progress.transferred_bytes,
            progress.deleted_bytes
        ))
    })
}

/// The error sub-document to store. Encoding strings and a date cannot fail
/// in practice; if it did, it is a `500`, not a panic (B21).
pub(crate) fn error_document(error: &InboxError) -> Result<Document, AppError> {
    mongodb::bson::to_document(error)
        .map_err(|e| AppError::InternalError(format!("failed to encode inbox error: {e}")))
}

/// Apply a version-conditional update; map zero matched docs to Conflict.
///
/// This is the optimistic-locking primitive used by every state transition
/// handler. The filter is `{_id, version}` (the version read when the inbox
/// was fetched). If no document matches, the inbox was modified concurrently
/// and the transition is rejected with a `409 Conflict` per the documented
/// contract (`state-machine.md` Optimistic Locking).
pub(crate) async fn apply_versioned_update(
    store: &Arc<dyn InboxStore>,
    id: &ObjectId,
    version: u32,
    update: &Document,
) -> Result<(), AppError> {
    let result = store
        .update_one(doc! { "_id": id, "version": version }, update.clone())
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;

    if result.matched_count == 0 {
        return Err(AppError::Conflict(
            "Inbox state was modified concurrently".to_string(),
        ));
    }

    Ok(())
}

/// Outcome of the `*/start` replay check (D-B1.4, REVIEW.md B7).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartReplay {
    /// The inbox is already in `target` with this `job_id`: the earlier
    /// `*/start` committed (its response was probably lost). Return the inbox
    /// as-is, with no write.
    AlreadyStarted,
    /// Not a replay: run the normal source-state check and transition.
    Proceed,
}

/// Make `*/start` idempotent for the same `job_id`.
///
/// Citadel retries `*/start` after a timeout. Without this check, a retry
/// whose first attempt had already committed gets a 422, and Citadel would
/// abandon a job that Barbican already recorded, leaving the inbox stuck
/// (B7).
///
/// - Inbox in `target` with `current_job_id == job_id` → `AlreadyStarted`.
/// - Inbox in `target` with a different (or no) `job_id` → `409 Conflict`:
///   another operation owns the inbox.
/// - Anything else → `Proceed`.
pub(crate) fn check_start_replay(
    inbox: &common::InboxDB,
    target: InboxStatus,
    job_id: &str,
) -> Result<StartReplay, AppError> {
    if inbox.status != target {
        return Ok(StartReplay::Proceed);
    }
    if inbox.current_job_id.as_deref() == Some(job_id) {
        Ok(StartReplay::AlreadyStarted)
    } else {
        Err(AppError::Conflict(format!(
            "Inbox is already {:?} under another job",
            target
        )))
    }
}

/// Fallback applied when the fire-and-forget Citadel **create** trigger
/// fails (D2).
///
/// Transitions an inbox stuck in `Active`/`Creating` to `Failed` with the
/// given error code, so it never sits there indefinitely when Citadel is
/// down. A benign `409` (the inbox already transitioned, e.g. a retry
/// succeeded) is logged and swallowed.
///
/// Publish and delete no longer use this: their trigger is synchronous
/// (D-B1.2), Barbican never moves the inbox before Citadel does, and a failed
/// trigger leaves the inbox in its original state.
pub(crate) async fn apply_trigger_failure(
    store: &Arc<dyn InboxStore>,
    id: &ObjectId,
    error_code: &str,
    error_message: &str,
) -> Result<(), AppError> {
    let mut inbox = store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;

    // Only the states owned by the create trigger may be failed by this path.
    // Anything else (including Publishing/Deleting, which Citadel owns) is
    // left alone.
    let in_progress = matches!(inbox.status, InboxStatus::Active | InboxStatus::Creating);
    if !in_progress {
        return Ok(());
    }

    let now = chrono::Utc::now();
    let error = InboxError {
        code: error_code.to_string(),
        message: error_message.to_string(),
        job_id: inbox.current_job_id.clone().unwrap_or_default(),
        occurred_at: now,
    };

    inbox.status = InboxStatus::Failed;
    inbox.error = Some(error.clone());
    inbox.progress = None;
    inbox.updated_at = now;

    let error_doc = error_document(&error)?;
    let update = doc! {
        "$set": {
            "status": "failed",
            "error": error_doc,
            "current_job_id": inbox.current_job_id.clone(),
            "progress": None::<mongodb::bson::Document>,
            "updated_at": stored_datetime(&inbox.updated_at),
            "version": inbox.version + 1,
        }
    };

    match apply_versioned_update(store, id, inbox.version, &update).await {
        Ok(()) => {
            tracing::warn!(
                "Inbox {} marked failed after Citadel trigger failure ({})",
                id,
                error_code
            );
            Ok(())
        }
        // Benign: inbox already transitioned concurrently (e.g. a retried
        // trigger succeeded) — nothing to roll back.
        Err(AppError::Conflict(_)) => Ok(()),
        Err(e) => Err(e),
    }
}
