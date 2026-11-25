use axum::extract::{Query, State};
use mongodb::bson::doc;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::AppState;
use common::{AppError, AppJson, InboxDB};

/// Query parameters for listing inboxes
#[derive(Debug, Deserialize)]
pub struct ListInboxesQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: u64,
    #[serde(default)]
    pub offset: u64,
}

fn default_limit() -> u64 {
    100
}

/// Largest page size; larger `limit` values are clamped to it.
pub const MAX_LIMIT: u64 = 1000;

/// Check and normalise paging parameters (REVIEW.md rev. 2, B22).
///
/// - `limit = 0` is rejected: MongoDB treats a limit of 0 as "no limit", so
///   it used to bypass the [`MAX_LIMIT`] cap and return every inbox.
/// - `limit > MAX_LIMIT` is clamped (as before).
/// - `offset` must fit MongoDB's signed 64-bit `skip`; `offset + count`
///   used to overflow for `offset = u64::MAX`.
pub(crate) fn page(limit: u64, offset: u64) -> Result<(u64, u64), AppError> {
    if limit == 0 {
        return Err(AppError::ValidationError(
            "limit must be at least 1".to_string(),
        ));
    }
    if offset > i64::MAX as u64 {
        return Err(AppError::ValidationError(format!(
            "offset must not exceed {}",
            i64::MAX
        )));
    }
    Ok((limit.min(MAX_LIMIT), offset))
}

/// Paginated inbox list response envelope
#[derive(Debug, Serialize)]
pub struct ListInboxesResponse {
    pub inboxes: Vec<InboxDB>,
    pub total: u64,
    pub limit: u64,
    pub offset: u64,
    pub has_more: bool,
}

/// Handler to list all inboxes with optional filtering and pagination
pub async fn list_inboxes(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ListInboxesQuery>,
) -> Result<AppJson<ListInboxesResponse>, AppError> {
    let mut filter = doc! {};

    // Filter by status if provided
    if let Some(status) = params.status {
        filter.insert("status", status);
    }

    let (limit, offset) = page(params.limit, params.offset)?;

    let mut find_options = mongodb::options::FindOptions::default();
    find_options.limit = Some(limit as i64);
    find_options.skip = Some(offset);

    let results = state
        .store
        .find_many(filter.clone(), find_options)
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;

    let total = state
        .store
        .count(filter)
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;

    let has_more = offset.saturating_add(results.len() as u64) < total;

    Ok(AppJson::new(ListInboxesResponse {
        inboxes: results,
        total,
        limit,
        offset,
        has_more,
    }))
}
