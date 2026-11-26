use axum::{
    Extension,
    extract::{Query, State},
};
use mongodb::bson::doc;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::AppState;
use crate::handlers::ownership::{caller_username, is_admin};
use common::{AppError, AppJson, Claims, InboxDB};

/// Query parameters for listing inboxes
#[derive(Debug, Deserialize)]
pub struct ListInboxesQuery {
    #[serde(default)]
    pub status: Option<String>,
    /// Only inboxes owned by this username. `admin` only; anyone else gets
    /// `403` (they only ever see their own inboxes anyway).
    #[serde(default)]
    pub owner: Option<String>,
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

/// The owner filter for a list request (DESIGN_GOALS F11).
///
/// - `admin`: every inbox, or only `?owner=` if given.
/// - Anyone else: only their own inboxes; `?owner=` is `403`, and a token
///   without a username owns nothing (`403`, it could never see a result).
pub(crate) fn owner_filter(
    admin: bool,
    caller: Option<&str>,
    requested: Option<&str>,
) -> Result<Option<String>, AppError> {
    if admin {
        return Ok(requested.map(str::to_string));
    }
    if requested.is_some() {
        return Err(AppError::Forbidden(
            "the owner filter is only available to admins".to_string(),
        ));
    }
    caller
        .map(|u| Some(u.to_string()))
        .ok_or_else(|| AppError::Forbidden("the token has no preferred_username".to_string()))
}

/// Handler to list inboxes with optional filtering and pagination.
///
/// Non-admins see only their own inboxes (see `owner_filter`).
pub async fn list_inboxes(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Query(params): Query<ListInboxesQuery>,
) -> Result<AppJson<ListInboxesResponse>, AppError> {
    let mut filter = doc! {};

    if let Some(owner) = owner_filter(
        is_admin(&state, &claims),
        caller_username(&claims),
        params.owner.as_deref(),
    )? {
        filter.insert("owner.username", owner);
    }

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
