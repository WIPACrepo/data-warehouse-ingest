//! Database helpers for Barbican
//!
//! Provides typed collection access plus idempotent index management for the
//! shared `inboxes` collection.

use mongodb::{Collection, IndexModel, options::IndexOptions};

use common::InboxDB;

/// Name of the unique `{destination, warehouse_path}` index (paths are
/// unique per destination).
pub const UNIQ_WAREHOUSE_PATH_INDEX: &str = "uniq_destination_warehouse_path";

/// Name of the index serving per-owner inbox lists (DESIGN_GOALS F11).
pub const OWNER_INDEX: &str = "owner_created";

/// Index for listing a user's inboxes: `owner.username`, newest first.
pub fn owner_index_spec() -> IndexModel {
    IndexModel::builder()
        .keys(mongodb::bson::doc! { "owner.username": 1, "created_at": -1 })
        .options(
            IndexOptions::builder()
                .name(OWNER_INDEX.to_string())
                .build(),
        )
        .build()
}

/// Build the unique index spec on `{destination, warehouse_path}`
/// (idempotent).
///
/// A pure helper so it can be unit-tested without touching MongoDB; the
/// caller performs the actual `create_index_one` I/O.
pub fn ensure_inbox_indexes_spec() -> IndexModel {
    IndexModel::builder()
        .keys(mongodb::bson::doc! { "destination": 1, "warehouse_path": 1 })
        .options(
            IndexOptions::builder()
                .unique(true)
                .name(UNIQ_WAREHOUSE_PATH_INDEX.to_string())
                .build(),
        )
        .build()
}

/// Ensure the `inboxes` collection has the unique `warehouse_path` index
/// and the owner index.
///
/// Idempotent (`create_index_one` is a no-op if the index already exists).
/// Errors are logged and swallowed so a pre-existing index with a different
/// shape does not prevent service startup (operators should recreate the
/// index manually if the shape ever differs from the spec).
pub async fn ensure_inbox_indexes(collection: &Collection<InboxDB>) {
    let spec = ensure_inbox_indexes_spec();
    match collection.create_index(spec).await {
        Ok(_) => {
            tracing::info!(
                "Ensured unique index {} on warehouse_path",
                UNIQ_WAREHOUSE_PATH_INDEX
            );
        }
        Err(e) => {
            tracing::warn!(
                "Failed to ensure unique index {} on warehouse_path: {} \
                 (if the index already exists with a different shape, recreate it manually)",
                UNIQ_WAREHOUSE_PATH_INDEX,
                e
            );
        }
    }
    if let Err(e) = collection.create_index(owner_index_spec()).await {
        tracing::warn!("Failed to ensure index {}: {}", OWNER_INDEX, e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ensure_inbox_indexes_spec_is_unique_on_warehouse_path() {
        let spec = ensure_inbox_indexes_spec();
        let keys: Vec<_> = spec.keys.keys().cloned().collect();
        assert_eq!(keys, vec!["destination", "warehouse_path"]);
        let options = spec.options.unwrap();
        assert_eq!(options.unique, Some(true));
        assert_eq!(options.name.as_deref(), Some(UNIQ_WAREHOUSE_PATH_INDEX));
    }

    #[test]
    fn test_owner_index_spec() {
        let spec = owner_index_spec();
        let keys: Vec<_> = spec.keys.keys().cloned().collect();
        assert_eq!(keys, vec!["owner.username", "created_at"]);
        assert_eq!(spec.options.unwrap().name.as_deref(), Some(OWNER_INDEX));
    }
}
