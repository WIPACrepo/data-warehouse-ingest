//! Integration test (MongoDB): the real `citadel-job` binary signs its
//! callback with its own job key and the real Citadel router accepts it;
//! with another job's key the same callback is refused (architecture
//! decision 25).
//!
//! Run with: `cargo test -p citadel --test job_signing --features integration-tests`

#![cfg(feature = "integration-tests")]

mod support;

use std::sync::Arc;

use mongodb::bson::{doc, oid::ObjectId};

use citadel::jobs::executor::MockExecutor;
use citadel::jobs::job_key::derive_job_key;
use citadel::jobs::types::{JobStatus, JobType};
use citadel::models::JobDB;
use support::{RecordingTransitioner, fresh_db};

/// The master secret `support::app_state` loads.
const MASTER: &str = "s";

/// A `running` delete job for a fresh inbox directory.
fn delete_job() -> (JobDB, tempfile::TempDir) {
    let inbox_id = ObjectId::new();
    let mut job = JobDB::new(
        format!("job-{}", ObjectId::new()),
        inbox_id,
        JobType::DeleteInbox {
            inbox_id,
            owner_uid: Some(5000),
        },
        "mock",
    );
    job.status = JobStatus::Running;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("inbox")).unwrap();
    std::fs::write(dir.path().join("inbox/f"), "x").unwrap();
    (job, dir)
}

/// Run `citadel-job` for `job` with `key` as its job key; true on exit 0.
async fn run_job(job: &JobDB, dir: &std::path::Path, citadel_url: &str, key: &str) -> bool {
    let key_file = dir.join("job-key");
    std::fs::write(&key_file, key).unwrap();
    tokio::process::Command::new(env!("CARGO_BIN_EXE_citadel-job"))
        .env_clear()
        .env("JOB_ID", &job.job_id)
        .env("JOB_TYPE", "delete_inbox")
        .env("INBOX_ID", job.inbox_id.to_hex())
        .env("INBOX_PATH", dir.join("inbox"))
        .env(
            "CITADEL_CALLBACK_URL",
            format!("{citadel_url}/api/v1/job/callback"),
        )
        .env("CITADEL_JOB_KEY_FILE", &key_file)
        .env("CITADEL_INBOX_OWNERSHIP", "off")
        .env(common::config::TESTING_MODE_VAR, "1")
        .status()
        .await
        .unwrap()
        .success()
}

#[tokio::test]
async fn test_citadel_job_signs_its_own_callbacks_only() {
    let (client, config) = fresh_db("citadel_signing").await;
    citadel::db::ensure_citadel_indexes(&client, &config)
        .await
        .ok();
    let state = support::app_state(
        &config,
        &client,
        Arc::new(RecordingTransitioner::default()),
        Arc::new(MockExecutor::new(config.clone())),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, citadel::create_app(state))
            .await
            .unwrap();
    });

    let jobs = citadel::db::jobs_collection(&client, &config);
    let status = |job_id: String| {
        let jobs = jobs.clone();
        async move {
            jobs.find_one(doc! { "job_id": job_id })
                .await
                .unwrap()
                .unwrap()
                .status
        }
    };

    // Its own key: the callback is accepted and the job completes.
    let (job, dir) = delete_job();
    jobs.insert_one(&job).await.unwrap();
    let ok = run_job(&job, dir.path(), &url, &derive_job_key(MASTER, &job.job_id)).await;
    assert!(ok, "citadel-job must exit 0 once its callback is accepted");
    assert_eq!(status(job.job_id.clone()).await, JobStatus::Completed);

    // Another job's key (what a compromised pod of that job holds): every
    // callback attempt is refused and the job is left as it was.
    let (job, dir) = delete_job();
    jobs.insert_one(&job).await.unwrap();
    // (The process's exit code reflects its work, not the callback: a
    // missed callback is settled by the poller, so it is not asserted.)
    run_job(
        &job,
        dir.path(),
        &url,
        &derive_job_key(MASTER, "some-other-job"),
    )
    .await;
    assert_eq!(status(job.job_id.clone()).await, JobStatus::Running);

    client.database(&config.mongodb_database).drop().await.ok();
}
