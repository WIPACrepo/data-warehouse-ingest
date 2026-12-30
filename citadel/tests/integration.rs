//! Integration tests for Citadel — requires MongoDB running locally.
//!
//! Run with: `cargo test -p citadel --test integration --features integration-tests`

#![cfg(feature = "integration-tests")]

use citadel::config::CitadelConfig;
use citadel::jobs::types::{JobStatus, JobType};
use citadel::models::JobDB;
use mongodb::bson::doc;
use mongodb::bson::oid::ObjectId;

/// Verify database connectivity and job collection CRUD
#[tokio::test]
async fn test_db_lifecycle() {
    let config = CitadelConfig::from_env().unwrap_or_default();
    let client = common::db_setup(&config.mongodb_uri, &config.mongodb_database)
        .await
        .expect("Failed to connect to MongoDB");

    let jobs_coll = client
        .database(&config.mongodb_database)
        .collection::<JobDB>("jobs");

    // Insert
    let job = JobDB::new(
        "integration-test-job".to_string(),
        ObjectId::new(),
        JobType::PublishInbox {
            inbox_id: ObjectId::new(),
            notify_catalog: true,
            notify_lta: true,
            warehouse_path: "/test/warehouse".to_string(),
            owner_uid: Some(5000),
            declared_size: None,
            destination: "warehouse".to_string(),
        },
        "integration",
    );
    let insert_result = jobs_coll.insert_one(job).await;
    assert!(
        insert_result.is_ok(),
        "Failed to insert job: {:?}",
        insert_result.err()
    );

    // Query
    let found = jobs_coll
        .find_one(doc! { "job_id": "integration-test-job" })
        .await
        .expect("Failed to query job");
    assert!(found.is_some(), "Job not found after insert");
    assert_eq!(found.unwrap().status, JobStatus::Queued);

    // Cleanup
    jobs_coll
        .delete_one(doc! { "job_id": "integration-test-job" })
        .await
        .expect("Failed to delete job");
}

/// A fresh database with the callback-nonce indexes, for one nonce test.
async fn nonce_db() -> (
    mongodb::Client,
    CitadelConfig,
    mongodb::Collection<citadel::models::CallbackNonceDB>,
) {
    let config = CitadelConfig {
        mongodb_database: format!("citadel_nonce_{}", ObjectId::new()),
        ..CitadelConfig::from_env().unwrap_or_default()
    };
    let client = common::db_setup(&config.mongodb_uri, &config.mongodb_database)
        .await
        .expect("Failed to connect to MongoDB");
    citadel::db::ensure_citadel_indexes(&client, &config)
        .await
        .expect("indexes");
    let coll = citadel::db::callback_nonces_collection(&client, &config);
    (client, config, coll)
}

/// `expires_at` is stored as a BSON date (so the TTL index can delete
/// it), and both indexes exist.
#[tokio::test]
async fn test_nonce_dates_are_bson_dates_and_indexes_exist() {
    use citadel::db::{NONCE_UNIQUE_INDEX, TTL_EXPIRES_AT_INDEX};
    let (client, config, coll) = nonce_db().await;
    let now = chrono::Utc::now();
    citadel::db::claim_nonce(&coll, "n-date", now + chrono::Duration::seconds(300), now)
        .await
        .unwrap();

    let raw = client
        .database(&config.mongodb_database)
        .collection::<mongodb::bson::Document>("callback_nonces")
        .find_one(doc! { "nonce": "n-date" })
        .await
        .unwrap()
        .expect("nonce stored");
    assert!(
        matches!(
            raw.get("expires_at"),
            Some(mongodb::bson::Bson::DateTime(_))
        ),
        "expires_at must be a BSON date: {raw:?}"
    );
    assert!(matches!(
        raw.get("created_at"),
        Some(mongodb::bson::Bson::DateTime(_))
    ));
    // The typed model reads it back.
    assert!(
        coll.find_one(doc! { "nonce": "n-date" })
            .await
            .unwrap()
            .is_some()
    );

    let names = coll.list_index_names().await.unwrap();
    assert!(names.iter().any(|n| n == TTL_EXPIRES_AT_INDEX), "{names:?}");
    assert!(names.iter().any(|n| n == NONCE_UNIQUE_INDEX), "{names:?}");

    client.database(&config.mongodb_database).drop().await.ok();
}

/// A live nonce is a replay; an expired one may be used again.
#[tokio::test]
async fn test_claim_nonce_rejects_live_and_recycles_expired() {
    use citadel::db::{NonceClaim, claim_nonce};
    let (client, config, coll) = nonce_db().await;
    let now = chrono::Utc::now();
    let later = now + chrono::Duration::seconds(300);

    assert_eq!(
        claim_nonce(&coll, "n1", later, now).await.unwrap(),
        NonceClaim::Claimed
    );
    assert_eq!(
        claim_nonce(&coll, "n1", later, now).await.unwrap(),
        NonceClaim::Reused
    );

    // After expiry (TTL cleanup may not have run yet) the nonce is reusable,
    // and the claim refreshes the window.
    let after = later + chrono::Duration::seconds(1);
    let next = after + chrono::Duration::seconds(300);
    assert_eq!(
        claim_nonce(&coll, "n1", next, after).await.unwrap(),
        NonceClaim::Claimed
    );
    assert_eq!(
        claim_nonce(&coll, "n1", next, after).await.unwrap(),
        NonceClaim::Reused
    );
    assert_eq!(
        coll.count_documents(doc! { "nonce": "n1" }).await.unwrap(),
        1,
        "the unique index keeps one row per nonce"
    );

    client.database(&config.mongodb_database).drop().await.ok();
}

/// Concurrent claims of one nonce get exactly one success (the old
/// find_one + insert_one let several through).
#[tokio::test]
async fn test_concurrent_claims_have_one_winner() {
    use citadel::db::{NonceClaim, claim_nonce};
    let (client, config, coll) = nonce_db().await;
    let now = chrono::Utc::now();
    let later = now + chrono::Duration::seconds(300);

    let claims = (0..16).map(|_| {
        let coll = coll.clone();
        tokio::spawn(async move { claim_nonce(&coll, "race", later, now).await.unwrap() })
    });
    let mut claimed = 0;
    for handle in claims {
        if handle.await.unwrap() == NonceClaim::Claimed {
            claimed += 1;
        }
    }
    assert_eq!(claimed, 1);

    client.database(&config.mongodb_database).drop().await.ok();
}

/// The metadata poll finds the inbox by its `ObjectId` and reports its
/// status. (The old query used the id as a string, which never matched a
/// stored `_id`, so every publish was cancelled.)
#[tokio::test]
async fn test_metadata_poll_finds_inbox_by_object_id() {
    use citadel::jobs::metadata_poll::{PollObservation, observe};
    use common::InboxStatus;

    let config = CitadelConfig::from_env().unwrap_or_default();
    let client = common::db_setup(&config.mongodb_uri, &config.mongodb_database)
        .await
        .expect("Failed to connect to MongoDB");
    // Private collection so parallel tests cannot interfere.
    let coll = client
        .database(&config.mongodb_database)
        .collection::<common::InboxDB>(&format!("b4_poll_{}", ObjectId::new()));

    let inbox = common::test_utils::create_test_inbox_with_status("b4", 1, InboxStatus::Publishing);
    let id = inbox.id.unwrap();
    coll.insert_one(&inbox).await.expect("insert inbox");

    // The query that used to be issued: `_id` as a string never matches.
    let by_string = coll
        .find_one(doc! { "_id": id.to_hex() })
        .await
        .expect("query");
    assert!(
        by_string.is_none(),
        "a string _id must not match an ObjectId"
    );

    assert_eq!(
        observe(&coll, &id).await,
        PollObservation::Found(InboxStatus::Publishing)
    );
    assert_eq!(
        observe(&coll, &ObjectId::new()).await,
        PollObservation::NotFound
    );

    coll.drop().await.expect("drop collection");
}
