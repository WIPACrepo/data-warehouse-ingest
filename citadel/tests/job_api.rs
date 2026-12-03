//! Integration tests (MongoDB) for the job read API and progress storage.
//!
//! Run with: `cargo test -p citadel --test job_api --features integration-tests`

#![cfg(feature = "integration-tests")]

mod support;

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use mongodb::bson::{doc, oid::ObjectId};

use citadel::error::AppError;
use citadel::handlers::get_job::get_job;
use citadel::handlers::job_progress::{JobProgressRequest, JobProgressResponse, job_progress};
use citadel::handlers::list_jobs::{JOB_STATUSES, ListJobsParams, list_jobs};
use citadel::jobs::executor::MockExecutor;
use citadel::jobs::types::{JobStatus, JobType};
use citadel::middleware::job_auth::JobCaller;
use citadel::models::JobDB;
use support::{RecordingTransitioner, citadel_claims, fresh_db};

fn job(status: JobStatus) -> JobDB {
    let inbox_id = ObjectId::new();
    let mut job = JobDB::new(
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
    );
    job.status = status;
    job
}

/// `timed_out` is reported as stored and documented (it came out as
/// `timedout`).
#[tokio::test]
async fn test_get_job_reports_snake_case_status() {
    let (client, config) = fresh_db("citadel_jobapi").await;
    let state = support::app_state(
        &config,
        &client,
        Arc::new(RecordingTransitioner::default()),
        Arc::new(MockExecutor::new(config.clone())),
    );
    let j = job(JobStatus::TimedOut);
    citadel::db::jobs_collection(&client, &config)
        .insert_one(&j)
        .await
        .unwrap();

    let (_, Json(body)) = get_job(
        State(state),
        Extension(citadel_claims(&["read"])),
        Path(j.job_id.clone()),
    )
    .await
    .unwrap();
    assert_eq!(serde_json::to_value(&body).unwrap()["status"], "timed_out");
    client.database(&config.mongodb_database).drop().await.ok();
}

/// Bad filters are a 400: unknown status, `limit=0`, unparsable `inbox_id`.
#[tokio::test]
async fn test_list_jobs_rejects_bad_parameters() {
    let (client, config) = fresh_db("citadel_jobapi").await;
    let state = support::app_state(
        &config,
        &client,
        Arc::new(RecordingTransitioner::default()),
        Arc::new(MockExecutor::new(config.clone())),
    );
    // Each of these used to match nothing, or the whole collection
    // (limit 0 means "no limit" to MongoDB; a bad inbox_id was ignored).
    for bad in [
        serde_json::json!({ "status": "timedout" }),
        serde_json::json!({ "limit": 0 }),
        serde_json::json!({ "inbox_id": "not-an-id" }),
    ] {
        let query: ListJobsParams = serde_json::from_value(bad.clone()).unwrap();
        let err = list_jobs(
            State(state.clone()),
            Extension(citadel_claims(&["read"])),
            Query(query),
        )
        .await
        .expect_err("must be rejected");
        assert!(
            matches!(err, AppError::ValidationError(_)),
            "{bad}: {err:?}"
        );
    }
    assert!(JOB_STATUSES.contains(&"timed_out"));
    client.database(&config.mongodb_database).drop().await.ok();
}

async fn report(
    state: &citadel::AppState,
    job_id: &str,
    processed_files: u64,
) -> JobProgressResponse {
    let request: JobProgressRequest = serde_json::from_value(serde_json::json!({
        "job_id": job_id,
        "phase": "transferring",
        "total_files": 10,
        "processed_files": processed_files,
        "total_bytes": 1000,
        "transferred_bytes": processed_files * 100,
    }))
    .unwrap();
    let (status, Json(answer)) = job_progress(
        State(state.clone()),
        Extension(JobCaller::Admin {
            subject: "tester".into(),
        }),
        Json(request),
    )
    .await
    .unwrap();
    assert_eq!(status, axum::http::StatusCode::OK);
    answer
}

/// Architecture decision 13: the bail-out decision comes back in the progress
/// response (the job pod has no MongoDB access). Only a confirmed status
/// other than `publishing` stops a publish; a missing inbox does not; a
/// delete job is never stopped this way.
#[tokio::test]
async fn test_progress_response_carries_bail_out() {
    use common::InboxStatus;
    let (client, config) = fresh_db("citadel_jobapi").await;
    let state = support::app_state(
        &config,
        &client,
        Arc::new(RecordingTransitioner::default()),
        Arc::new(MockExecutor::new(config.clone())),
    );
    let jobs = citadel::db::jobs_collection(&client, &config);
    let inboxes = citadel::db::inboxes_collection(&client, &config);

    // Inbox missing: keep going (most likely a configuration mistake).
    let publish = job(JobStatus::Running);
    jobs.insert_one(&publish).await.unwrap();
    assert_eq!(
        report(&state, &publish.job_id, 1).await,
        JobProgressResponse::proceed()
    );

    // Inbox publishing: keep going.
    let mut inbox =
        common::test_utils::create_test_inbox_with_status("s2", 1, InboxStatus::Publishing);
    inbox.id = Some(publish.inbox_id);
    inboxes.insert_one(&inbox).await.unwrap();
    assert_eq!(
        report(&state, &publish.job_id, 2).await,
        JobProgressResponse::proceed()
    );

    // Inbox left `publishing`: stop.
    inboxes
        .update_one(
            doc! { "_id": publish.inbox_id },
            doc! { "$set": { "status": "failed" } },
        )
        .await
        .unwrap();
    let answer = report(&state, &publish.job_id, 3).await;
    assert!(answer.stop, "{answer:?}");
    assert!(answer.stop_reason.unwrap().contains("Failed"));

    // A delete job is not stopped by the inbox status.
    let mut delete = job(JobStatus::Running);
    delete.job_type = JobType::DeleteInbox {
        inbox_id: publish.inbox_id,
        owner_uid: Some(5000),
    };
    jobs.insert_one(&delete).await.unwrap();
    assert_eq!(
        report(&state, &delete.job_id, 1).await,
        JobProgressResponse::proceed()
    );
    client.database(&config.mongodb_database).drop().await.ok();
}

/// Progress is stored on a running job (it was never written), and a late
/// report does not change a finished job.
#[tokio::test]
async fn test_progress_is_stored_while_running_only() {
    let (client, config) = fresh_db("citadel_jobapi").await;
    let barbican = Arc::new(RecordingTransitioner::default());
    let state = support::app_state(
        &config,
        &client,
        barbican.clone(),
        Arc::new(MockExecutor::new(config.clone())),
    );
    let coll = citadel::db::jobs_collection(&client, &config);
    let running = job(JobStatus::Running);
    let finished = job(JobStatus::Completed);
    coll.insert_one(&running).await.unwrap();
    coll.insert_one(&finished).await.unwrap();

    report(&state, &running.job_id, 4).await;
    // A finished job: nothing stored or forwarded, and its pod is told to
    // stop.
    assert!(report(&state, &finished.job_id, 4).await.stop);
    let forwarded = barbican
        .calls()
        .iter()
        .filter(|(m, _)| m.ends_with("_progress"))
        .count();
    assert_eq!(forwarded, 1, "only the running job's progress is forwarded");

    // Only the phases citadel-job reports are accepted.
    let request: JobProgressRequest = serde_json::from_value(serde_json::json!({
        "job_id": running.job_id, "phase": "\u{1b}[31mpwned",
    }))
    .unwrap();
    let err = job_progress(
        State(state.clone()),
        Extension(JobCaller::Admin {
            subject: "tester".into(),
        }),
        Json(request),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AppError::ValidationError(_)), "{err:?}");

    let stored = coll
        .find_one(doc! { "job_id": &running.job_id })
        .await
        .unwrap()
        .unwrap();
    let progress = stored.progress.expect("progress stored");
    assert_eq!(
        (progress.processed_files, progress.processed_bytes),
        (4, 400)
    );
    assert_eq!(progress.phase, "transferring");
    assert_eq!(
        stored.version, running.version,
        "progress does not bump version"
    );

    let stored = coll
        .find_one(doc! { "job_id": &finished.job_id })
        .await
        .unwrap()
        .unwrap();
    assert!(stored.progress.is_none());
    client.database(&config.mongodb_database).drop().await.ok();
}

/// A published job whose inbox was not fully removed stays `completed` and
/// records `inbox_cleanup_incomplete` for operators.
#[tokio::test]
async fn test_incomplete_cleanup_is_recorded_on_completed_job() {
    use citadel::handlers::job_callback::{
        INBOX_CLEANUP_INCOMPLETE_CODE, JobCallbackRequest, job_callback,
    };
    let (client, config) = fresh_db("citadel_jobapi").await;
    let barbican = Arc::new(RecordingTransitioner::default());
    let state = support::app_state(
        &config,
        &client,
        barbican.clone(),
        Arc::new(MockExecutor::new(config.clone())),
    );
    let coll = citadel::db::jobs_collection(&client, &config);
    let j = job(JobStatus::Running);
    coll.insert_one(&j).await.unwrap();

    let request: JobCallbackRequest = serde_json::from_value(serde_json::json!({
        "job_id": j.job_id,
        "status": "completed",
        "result": {
            "success": true, "files_transferred": 2, "total_bytes": 5,
            "cleanup_complete": false,
        },
    }))
    .unwrap();
    let (status, _) = job_callback(
        State(state),
        Extension(JobCaller::Admin {
            subject: "tester".into(),
        }),
        Json(request),
    )
    .await
    .unwrap();
    assert_eq!(status, axum::http::StatusCode::OK);

    let stored = coll
        .find_one(doc! { "job_id": &j.job_id })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, JobStatus::Completed);
    assert!(
        stored
            .errors
            .iter()
            .any(|e| e.code == INBOX_CLEANUP_INCOMPLETE_CODE),
        "{:?}",
        stored.errors
    );
    assert_eq!(
        barbican.calls(),
        vec![("publish_complete".to_string(), String::new())]
    );
    client.database(&config.mongodb_database).drop().await.ok();
}
