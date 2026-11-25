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

/// Verify callback_nonces collection CRUD
#[tokio::test]
async fn test_nonce_lifecycle() {
    let config = CitadelConfig::from_env().unwrap_or_default();
    let client = common::db_setup(&config.mongodb_uri, &config.mongodb_database)
        .await
        .expect("Failed to connect to MongoDB");

    let nonces_coll = client
        .database(&config.mongodb_database)
        .collection::<citadel::models::CallbackNonceDB>("callback_nonces");

    let nonce = citadel::models::CallbackNonceDB::new("test-nonce-123".to_string());
    nonces_coll
        .insert_one(nonce)
        .await
        .expect("Failed to insert nonce");

    let found = nonces_coll
        .find_one(doc! { "nonce": "test-nonce-123" })
        .await
        .expect("Failed to query nonce");
    assert!(found.is_some(), "Nonce not found after insert");

    // Replay detection
    let replay = nonces_coll
        .find_one(doc! { "nonce": "test-nonce-123" })
        .await
        .expect("Failed to detect replay");
    assert!(replay.is_some(), "Replay nonce should exist");

    // Cleanup
    nonces_coll
        .delete_one(doc! { "nonce": "test-nonce-123" })
        .await
        .expect("Failed to delete nonce");
}

/// B4: the metadata poll finds the inbox by its `ObjectId` and reports its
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
