use axum::{
    Extension,
    extract::{Path, State},
};
use mongodb::bson::oid::ObjectId;
use std::sync::Arc;

use crate::AppState;
use crate::handlers::ownership::load_owned_inbox;
use common::{AppError, AppJson, Claims, InboxDB};

/// Handler to get an inbox by ID.
///
/// Only the owner and `admin` see an inbox; anyone else gets `404`, as for
/// an id that does not exist (see `handlers::ownership`).
pub async fn get_inbox(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<ObjectId>,
) -> Result<AppJson<InboxDB>, AppError> {
    load_owned_inbox(&state, &claims, &id)
        .await
        .map(AppJson::new)
}
