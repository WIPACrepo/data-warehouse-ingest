//! Integration tests (MongoDB) for job writes that must respect optimistic
//! locking.
//!
//! Run with: `cargo test -p citadel --test job_writes --features integration-tests`

#![cfg(feature = "integration-tests")]

mod support;

use std::sync::Arc;

use mongodb::bson::{doc, oid::ObjectId};

use citadel::error::AppError;
use citadel::handlers::compensate::{Operation, codes, compensate};
use citadel::handlers::job_start::record_running;
use citadel::jobs::executor::MockExecutor;
use citadel::jobs::types::{JobStatus, JobType};
use citadel::models::JobDB;
use support::{RecordingTransitioner, fresh_db};

fn publish_job() -> JobDB {
    let inbox_id = ObjectId::new();
    JobDB::new(
        format!("job-{}", ObjectId::new()),
        inbox_id,
        JobType::PublishInbox {
            inbox_id,
            notify_catalog: false,
            notify_lta: false,
            warehouse_path: "/w".into(),
            owner_uid: Some(5000),
            declared_size: None,
            destination: "warehouse".to_string(),
        },
        "mock",
    )
}

/// Normal path: `queued` → `running` with the executor id, version bumped.
#[tokio::test]
async fn test_record_running_promotes_queued_job() {
    let (client, config) = fresh_db("citadel_writes").await;
    let coll = citadel::db::jobs_collection(&client, &config);
    let job = publish_job();
    coll.insert_one(&job).await.unwrap();

    record_running(&coll, &job, "exec-1").await.unwrap();

    let stored = coll
        .find_one(doc! { "job_id": &job.job_id })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, JobStatus::Running);
    assert_eq!(stored.version, job.version + 1);
    assert_eq!(stored.executor.executor_id.as_deref(), Some("exec-1"));
    client.database(&config.mongodb_database).drop().await.ok();
}

/// A fast job's callback finished it before step 5. The old
/// whole-document `replace_one` put it back to `running` at version 0 and
/// dropped its result; now the callback's write is kept and only the
/// executor id is filled in.
#[tokio::test]
async fn test_record_running_keeps_a_finished_callback() {
    let (client, config) = fresh_db("citadel_writes").await;
    let coll = citadel::db::jobs_collection(&client, &config);
    let job = publish_job();
    coll.insert_one(&job).await.unwrap();

    // The callback's versioned terminal write.
    let now = chrono::Utc::now().to_rfc3339();
    coll.update_one(
        doc! { "job_id": &job.job_id, "version": job.version },
        doc! {
            "$set": {
                "status": "completed",
                "result": {
                    "success": true, "files_transferred": 3,
                    "total_bytes": 30, "completed_at": &now,
                },
            },
            "$inc": { "version": 1 },
        },
    )
    .await
    .unwrap();

    record_running(&coll, &job, "exec-1").await.unwrap();

    let stored = coll
        .find_one(doc! { "job_id": &job.job_id })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, JobStatus::Completed);
    assert_eq!(stored.version, job.version + 1);
    assert_eq!(stored.result.map(|r| r.files_transferred), Some(3));
    assert_eq!(stored.executor.executor_id.as_deref(), Some("exec-1"));
    client.database(&config.mongodb_database).drop().await.ok();
}

/// Compensation marks a `queued` job failed and bumps the version, but
/// never overwrites a job that has already finished.
#[tokio::test]
async fn test_compensation_is_guarded_and_versioned() {
    let (client, config) = fresh_db("citadel_writes").await;
    let coll = citadel::db::jobs_collection(&client, &config);
    let state = support::app_state(
        &config,
        &client,
        Arc::new(RecordingTransitioner::default()),
        Arc::new(MockExecutor::new(config.clone())),
    );
    let err = AppError::KubernetesError("simulated".into());

    // queued → failed, version + 1.
    let queued = publish_job();
    coll.insert_one(&queued).await.unwrap();
    compensate(
        &state,
        Operation::Publish,
        &queued.inbox_id,
        &queued.job_id,
        codes::EXECUTOR_ERROR,
        &err,
    )
    .await;
    let stored = coll
        .find_one(doc! { "job_id": &queued.job_id })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, JobStatus::Failed);
    assert_eq!(stored.version, queued.version + 1);

    // completed stays completed, version unchanged.
    let mut done = publish_job();
    done.status = JobStatus::Completed;
    done.version = 3;
    coll.insert_one(&done).await.unwrap();
    compensate(
        &state,
        Operation::Publish,
        &done.inbox_id,
        &done.job_id,
        codes::EXECUTOR_ERROR,
        &err,
    )
    .await;
    let stored = coll
        .find_one(doc! { "job_id": &done.job_id })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, JobStatus::Completed);
    assert_eq!(stored.version, 3);
    assert!(stored.errors.is_empty());

    client.database(&config.mongodb_database).drop().await.ok();
}
