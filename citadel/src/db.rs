//! Database helpers for Citadel
//!
//! Delegates to [`common::db`] for connection setup and provides typed
//! collection helpers for Citadel-specific models.

use common::db::db_collection as common_db_collection;
use mongodb::{Client, Collection, IndexModel, options::IndexOptions};

use crate::config::CitadelConfig;
use crate::models::{CallbackNonceDB, JobDB};

/// Collection names. `COLLECTION_INBOXES` is only the default; the inbox
/// collection in use is `CitadelConfig::mongodb_inbox_collection`.
pub const COLLECTION_INBOXES: &str = "inboxes";
pub const COLLECTION_JOBS: &str = "jobs";
pub const COLLECTION_CALLBACK_NONCES: &str = "callback_nonces";

/// Name of the TTL index on `callback_nonces.expires_at`.
pub const TTL_EXPIRES_AT_INDEX: &str = "ttl_expires_at";

/// Get the inboxes collection (shared with Barbican, read-only for Citadel),
/// named by `CITADEL_MONGODB_INBOX_COLLECTION`.
pub fn inboxes_collection(client: &Client, config: &CitadelConfig) -> Collection<common::InboxDB> {
    common_db_collection(
        client,
        &config.mongodb_database,
        &config.mongodb_inbox_collection,
    )
}

/// Get the jobs collection (Citadel-owned)
pub fn jobs_collection(client: &Client, config: &CitadelConfig) -> Collection<JobDB> {
    common_db_collection(client, &config.mongodb_database, COLLECTION_JOBS)
}

/// Get the callback nonces collection (Citadel-owned)
pub fn callback_nonces_collection(
    client: &Client,
    config: &CitadelConfig,
) -> Collection<CallbackNonceDB> {
    common_db_collection(client, &config.mongodb_database, COLLECTION_CALLBACK_NONCES)
}

/// Build the TTL index spec on `callback_nonces.expires_at` (pure helper).
///
/// A TTL index with `expire_after_seconds = 0` removes documents once their
/// `expires_at` passes, which keeps the nonce table bounded. It only works
/// because `expires_at` is a BSON date (see `CallbackNonceDB`).
pub fn ensure_citadel_indexes_spec() -> IndexModel {
    IndexModel::builder()
        .keys(mongodb::bson::doc! { "expires_at": 1 })
        .options(
            IndexOptions::builder()
                .expire_after(Some(std::time::Duration::from_secs(0)))
                .name(TTL_EXPIRES_AT_INDEX.to_string())
                .build(),
        )
        .build()
}

/// Name of the unique index on `callback_nonces.nonce`.
pub const NONCE_UNIQUE_INDEX: &str = "uniq_nonce";

/// Unique index on `callback_nonces.nonce` (pure helper). Makes nonce
/// lookups indexed and lets `claim_nonce` reject a live duplicate atomically
/// (REVIEW.md rev. 2, B9).
pub fn nonce_unique_index_spec() -> IndexModel {
    IndexModel::builder()
        .keys(mongodb::bson::doc! { "nonce": 1 })
        .options(
            IndexOptions::builder()
                .unique(true)
                .name(NONCE_UNIQUE_INDEX.to_string())
                .build(),
        )
        .build()
}

/// Name of the index serving the poller's self-heal query.
pub const JOB_SYNC_INDEX: &str = "status_barbican_synced_at";

/// Index on `jobs.{status, barbican_synced_at}` (pure helper): the self-heal
/// step reads only finished jobs Barbican has not accepted yet (B15).
pub fn job_sync_index_spec() -> IndexModel {
    IndexModel::builder()
        .keys(mongodb::bson::doc! { "status": 1, "barbican_synced_at": 1 })
        .options(
            IndexOptions::builder()
                .name(JOB_SYNC_INDEX.to_string())
                .build(),
        )
        .build()
}

/// Create the callback-nonce indexes (TTL on `expires_at`, unique `nonce`)
/// and the jobs self-heal index.
///
/// Idempotent. An error is returned, and Citadel does not start: without the
/// unique index two requests with the same nonce could both be accepted.
pub async fn ensure_citadel_indexes(
    client: &Client,
    config: &CitadelConfig,
) -> Result<(), mongodb::error::Error> {
    let coll = callback_nonces_collection(client, config);
    coll.create_index(ensure_citadel_indexes_spec()).await?;
    coll.create_index(nonce_unique_index_spec()).await?;
    jobs_collection(client, config)
        .create_index(job_sync_index_spec())
        .await?;
    tracing::info!(
        "Ensured indexes {}, {} (callback_nonces) and {} (jobs)",
        TTL_EXPIRES_AT_INDEX,
        NONCE_UNIQUE_INDEX,
        JOB_SYNC_INDEX
    );
    Ok(())
}

/// Outcome of [`claim_nonce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonceClaim {
    /// The nonce was unused (or its previous use has expired): recorded.
    Claimed,
    /// The nonce is in use and has not expired: a replay.
    Reused,
}

/// Record `nonce` until `expires_at`, atomically (REVIEW.md rev. 2, B9).
///
/// One upsert filtered on `{nonce, expires_at <= now}`:
/// - no document → inserted → `Claimed`;
/// - an expired document (TTL cleanup not run yet) → refreshed → `Claimed`;
/// - a live document → the filter does not match, the upsert's insert hits
///   the unique index (duplicate key) → `Reused`.
///
/// Two concurrent claims of one nonce therefore get exactly one `Claimed`.
/// This replaced a `find_one` + `insert_one` pair that both could pass.
pub async fn claim_nonce(
    coll: &Collection<CallbackNonceDB>,
    nonce: &str,
    expires_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<NonceClaim, mongodb::error::Error> {
    use mongodb::bson::{DateTime as BsonDateTime, doc};
    let now_bson = BsonDateTime::from_chrono(now);
    let result = coll
        .update_one(
            doc! { "nonce": nonce, "expires_at": { "$lte": now_bson } },
            doc! { "$set": {
                "created_at": now_bson,
                "expires_at": BsonDateTime::from_chrono(expires_at),
            } },
        )
        .upsert(true)
        .await;
    match result {
        Ok(_) => Ok(NonceClaim::Claimed),
        Err(e) if is_duplicate_key(&e) => Ok(NonceClaim::Reused),
        Err(e) => Err(e),
    }
}

/// True for a MongoDB duplicate-key error (code 11000).
fn is_duplicate_key(e: &mongodb::error::Error) -> bool {
    use mongodb::error::{ErrorKind, WriteFailure};
    match &*e.kind {
        ErrorKind::Write(WriteFailure::WriteError(w)) => w.code == 11000,
        ErrorKind::Command(c) => c.code == 11000,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nonce_unique_index_spec() {
        let spec = nonce_unique_index_spec();
        assert_eq!(spec.keys.get("nonce"), Some(&mongodb::bson::Bson::Int32(1)));
        let options = spec.options.unwrap();
        assert_eq!(options.unique, Some(true));
        assert_eq!(options.name.as_deref(), Some(NONCE_UNIQUE_INDEX));
    }

    #[test]
    fn test_ensure_citadel_indexes_spec_is_ttl_on_expires_at() {
        let spec = ensure_citadel_indexes_spec();
        let keys = &spec.keys;
        assert_eq!(keys.get("expires_at"), Some(&mongodb::bson::Bson::Int32(1)));
        let options = spec.options.unwrap();
        assert_eq!(
            options.expire_after,
            Some(std::time::Duration::from_secs(0))
        );
        assert_eq!(options.name.as_deref(), Some(TTL_EXPIRES_AT_INDEX));
    }
}
