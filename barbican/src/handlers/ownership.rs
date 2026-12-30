//! Inbox ownership checks (DESIGN_GOALS F11, Barbican decision 13).
//!
//! An inbox belongs to the user who created it (`InboxDB.owner`, taken from
//! the creator's token). Every per-inbox handler loads the inbox through
//! [`load_owned_inbox`], so the rule lives in one place:
//!
//! - the owner (token `preferred_username` equals `owner.username`) and any
//!   `admin` may see and act on the inbox;
//! - everyone else gets `404 inbox_not_found`, exactly as for an id that does
//!   not exist, so ids of other users' inboxes are not confirmed.

use mongodb::bson::{doc, oid::ObjectId};

use crate::AppState;
use common::{AppError, Claims, InboxDB, InboxOwner};

/// True when the caller holds Barbican's `admin` role.
pub(crate) fn is_admin(state: &AppState, claims: &Claims) -> bool {
    claims.is_admin(&state.auth_state.service_name)
}

/// The caller's username, if the token carries a non-empty one.
pub(crate) fn caller_username(claims: &Claims) -> Option<&str> {
    claims
        .preferred_username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
}

/// True when `claims` may see and act on `inbox` (owner or admin).
pub(crate) fn may_access(state: &AppState, claims: &Claims, inbox: &InboxDB) -> bool {
    is_admin(state, claims) || caller_username(claims) == Some(inbox.owner.username.as_str())
}

/// The token's user as a new inbox's owner (username plus POSIX ids from
/// the configured claims). A token that lacks them cannot create inboxes:
/// `403`, naming what is missing.
pub(crate) fn owner_from_claims(state: &AppState, claims: &Claims) -> Result<InboxOwner, AppError> {
    let config = &state.config;
    claims
        .posix_identity(&config.uid_claim, &config.gid_claim, config.owner_ids())
        .map_err(|e| {
            AppError::Forbidden(format!(
                "cannot create an inbox: {e} (the token must carry the user's \
                 preferred_username and POSIX ids)"
            ))
        })
}

/// Load inbox `id` if the caller may access it; otherwise `404`, the same
/// answer as for a missing inbox.
pub(crate) async fn load_owned_inbox(
    state: &AppState,
    claims: &Claims,
    id: &ObjectId,
) -> Result<InboxDB, AppError> {
    let inbox = state
        .store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;
    if !may_access(state, claims, &inbox) {
        return Err(AppError::InboxNotFound(id.to_string()));
    }
    Ok(inbox)
}
