use axum::{
    Extension,
    extract::{Json, State},
    http::StatusCode,
};
use mongodb::bson::doc;
use serde::Serialize;
use std::sync::Arc;

use crate::AppState;
use crate::handlers::ownership::owner_from_claims;
use common::{AppError, AppJson, Claims, CreateInbox, InboxStatus};

/// Response body for inbox creation (202 Accepted)
#[derive(Debug, Serialize)]
pub struct CreateInboxResponse {
    pub inbox_id: String,
    pub status: String,
    pub message: String,
}

/// Handler to create a new inbox
///
/// Inserts an `Active` inbox and fires the Citadel create trigger
/// asynchronously, returning `202 Accepted` immediately. `warehouse_path`
/// must pass `common::warehouse` rules and is stored canonically
/// (`/a/b`). A path that is taken, or nested with another open inbox's path
/// (or above a published one), is rejected with 400
/// (`common::warehouse::conflict_filter`); the unique index on
/// `warehouse_path` turns a concurrent exact duplicate into a 409.
///
/// The caller becomes the inbox's owner: `preferred_username` and the POSIX
/// uid/gid from the configured token claims (never from the request body).
/// A token without them gets `403` (see `handlers::ownership`).
pub async fn create_inbox(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Json(input): Json<CreateInbox>,
) -> Result<(StatusCode, AppJson<CreateInboxResponse>), AppError> {
    // Identity first: a caller who cannot own an inbox learns that before
    // anything about warehouse paths.
    let owner = owner_from_claims(&state, &claims)?;

    // Validate the path and store its one canonical spelling, so `/a//b/`
    // and `/a/b` collide on the unique index.
    let warehouse_path = common::warehouse::canonical_warehouse_path(&input.warehouse_path)
        .map_err(AppError::ValidationError)?;

    // The destination is stored resolved, so a later change of the default
    // never moves existing inboxes.
    let destination = input
        .destination
        .map(|d| d.trim().to_string())
        .unwrap_or_else(|| state.config.default_destination.clone());
    if !state.config.destinations.contains(&destination) {
        return Err(AppError::ValidationError(format!(
            "unknown destination '{destination}' (expected one of: {})",
            state.config.destinations.join(", ")
        )));
    }

    // Path rules (`common::warehouse::conflict_filter`): the exact path is
    // taken forever; an open inbox blocks paths above and below it; a
    // published one blocks paths above it. One query, friendly 400.
    //
    // Not atomic: two concurrent creates of nested paths can both pass.
    // The unique index still stops exact duplicates (409); for nesting the
    // worst case is a later publish of the outer path failing at Citadel's
    // commit (its destination is not empty), which the policy allows.
    let existing = state
        .store
        .find_one(common::warehouse::conflict_filter(
            &destination,
            &warehouse_path,
        ))
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;

    if let Some(existing) = existing {
        return Err(AppError::ValidationError(
            common::warehouse::conflict_message(&warehouse_path, &existing),
        ));
    }

    let now = chrono::Utc::now();
    let inbox = common::InboxDB {
        id: None,
        name: input.name,
        size: input.size,
        status: InboxStatus::Active,
        destination,
        warehouse_path,
        owner,
        inbox_path: None,
        lifetime: input.lifetime,
        archive_enabled: input.archive_enabled,
        archive_sites: input.archive_sites,
        version: 0,
        current_job_id: None,
        progress: None,
        error: None,
        created_at: now,
        updated_at: now,
    };

    let result = state.store.insert_one(inbox.clone()).await.map_err(|e| {
        use mongodb::error::ErrorKind;
        use mongodb::error::WriteFailure;
        let is_duplicate = matches!(&*e.kind, ErrorKind::Write(WriteFailure::WriteError(w))
                if w.code == 11000);
        if is_duplicate {
            AppError::Conflict("An inbox already exists for this warehouse path".to_string())
        } else {
            AppError::DatabaseError(e.to_string())
        }
    })?;

    let inserted_id = result.inserted_id.as_object_id();

    // Trigger Citadel create operation (fire-and-forget). On failure, apply
    // the in-Barbican fallback (D2) so the inbox never stays `Active`/stuck.
    if let Some(ref citadel) = state.citadel_client {
        let warehouse_path = inbox.warehouse_path.clone();
        let destination = inbox.destination.clone();
        let citadel_clone = citadel.clone();
        let store = state.store.clone();
        let id = inserted_id;
        let id_str = id.map(|v| v.to_hex()).unwrap_or_default();
        tokio::spawn(async move {
            match citadel_clone
                .trigger_create(&id_str, &destination, &warehouse_path)
                .await
            {
                Ok(resp) => tracing::info!("Citadel created inbox at {}", resp.inbox_path),
                Err(e) => {
                    tracing::error!("Failed to trigger Citadel create: {}", e);
                    if let Some(id) = id
                        && let Err(ferr) = crate::handlers::transition::apply_trigger_failure(
                            &store,
                            &id,
                            "citadel_trigger_failed",
                            &format!("Citadel create trigger failed: {}", e),
                        )
                        .await
                    {
                        tracing::warn!("Failed to apply create-trigger failure fallback: {}", ferr);
                    }
                }
            }
        });
    }

    Ok((
        StatusCode::ACCEPTED,
        AppJson::new(CreateInboxResponse {
            inbox_id: inserted_id.map(|id| id.to_hex()).unwrap_or_default(),
            status: "active".to_string(),
            message: "Inbox creation initiated".to_string(),
        }),
    ))
}
