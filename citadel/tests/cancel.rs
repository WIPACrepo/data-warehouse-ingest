//! Integration tests (MongoDB) for job cancellation (REVIEW.md rev. 2, B11):
//! - the cancel endpoint records a request (`cancelling`, 202) and asks the
//!   executor to stop the job; only `running` jobs can be cancelled;
//! - the job's own callback decides the outcome while it is `cancelling`;
//! - the poller finishes cancels that never report and tells Barbican.
//!
//! Run with: `cargo test -p citadel --test cancel --features integration-tests`

#![cfg(feature = "integration-tests")]

mod support;

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use mongodb::bson::{doc, oid::ObjectId};

use citadel::AppState;
use citadel::config::CitadelConfig;
use citadel::error::{AppError, Result};
use citadel::handlers::cancel_job::cancel_job;
use citadel::handlers::job_callback::{JobCallbackRequest, job_callback};
use citadel::handlers::publish_inbox::count_in_flight_jobs;
use citadel::jobs::executor::JobExecutor;
use citadel::jobs::types::{ExecutorJobState, JobStatus, JobType};
use citadel::middleware::job_auth::JobCaller;
use citadel::models::JobDB;
use citadel::polling::job_status::JobStatusPoller;
use support::{RecordingTransitioner, citadel_claims};

/// Executor that records `cancel` calls and can be told to fail them.
#[derive(Default)]
struct RecordingExecutor {
    cancels: Mutex<Vec<String>>,
    fail_cancel: bool,
}

#[async_trait::async_trait]
impl JobExecutor for RecordingExecutor {
    async fn submit(&self, _: &JobDB) -> Result<String> {
        Err(AppError::InternalError("unused".into()))
    }
    async fn cancel(&self, job_id: &str) -> Result<()> {
        self.cancels.lock().unwrap().push(job_id.to_string());
        if self.fail_cancel {
            return Err(AppError::KubernetesError("simulated delete failure".into()));
        }
        Ok(())
    }
    async fn status(&self, _: &str) -> Result<ExecutorJobState> {
        Err(AppError::KubernetesError("unused".into()))
    }
}

struct Fixture {
    state: AppState,
    barbican: Arc<RecordingTransitioner>,
    executor: Arc<RecordingExecutor>,
    client: mongodb::Client,
    config: CitadelConfig,
    job_id: String,
}

impl Fixture {
    /// Fresh database with a `publishing` inbox driven by one publish job in
    /// `status`.
    async fn new(status: JobStatus, fail_cancel: bool) -> Self {
        let config = CitadelConfig {
            mongodb_database: format!("citadel_cancel_{}", ObjectId::new()),
            job_cancel_grace_secs: 60,
            ..CitadelConfig::from_env().unwrap_or_default()
        };
        let client = common::db_setup(&config.mongodb_uri, &config.mongodb_database)
            .await
            .expect("Failed to connect to MongoDB");

        let inbox_id = ObjectId::new();
        let job_id = format!("job-{}", ObjectId::new());
        let mut inbox = common::test_utils::create_test_inbox_with_status(
            "cancel",
            0,
            common::InboxStatus::Publishing,
        );
        inbox.id = Some(inbox_id);
        inbox.current_job_id = Some(job_id.clone());
        citadel::db::inboxes_collection(&client, &config)
            .insert_one(&inbox)
            .await
            .unwrap();

        let mut job = JobDB::new(
            job_id.clone(),
            inbox_id,
            JobType::PublishInbox {
                inbox_id,
                notify_catalog: false,
                notify_lta: false,
                warehouse_path: "/test/warehouse/cancel".into(),
                owner_uid: Some(5000),
            },
            "mock",
        );
        job.status = status;
        job.executor.executor_id = Some(job_id.clone());
        citadel::db::jobs_collection(&client, &config)
            .insert_one(&job)
            .await
            .unwrap();

        let barbican = Arc::new(RecordingTransitioner::default());
        let executor = Arc::new(RecordingExecutor {
            fail_cancel,
            ..Default::default()
        });
        let auth_cfg =
            common::AuthConfig::from_lookup("CITADEL", common::test_utils::testing_mode_lookup)
                .unwrap();
        let state = AppState {
            config: Arc::new(config.clone()),
            auth_state: common::build_auth_state(&auth_cfg, "citadel"),
            storage_manager: Arc::new(citadel::storage::manager::StorageManager::new(&config)),
            barbican_client: barbican.clone(),
            executor: executor.clone(),
            catalog_notifier: Arc::new(citadel::integrations::catalog::NoOpCatalogNotifier),
            lta_notifier: Arc::new(citadel::integrations::lta::NoOpLtaNotifier),
            metrics: Arc::new(citadel::metrics::CitadelMetrics::new().unwrap()),
            db_client: Arc::new(client.clone()),
            callback_secret: Arc::new(tokio::sync::RwLock::new(Some("s".into()))),
        };
        Self {
            state,
            barbican,
            executor,
            client,
            config,
            job_id,
        }
    }

    async fn job(&self) -> JobDB {
        citadel::db::jobs_collection(&self.client, &self.config)
            .find_one(doc! { "job_id": &self.job_id })
            .await
            .unwrap()
            .expect("job")
    }

    async fn cancel(&self, roles: &[&str]) -> Result<StatusCode> {
        cancel_job(
            State(self.state.clone()),
            Extension(citadel_claims(roles)),
            Path(self.job_id.clone()),
        )
        .await
        .map(|(status, _)| status)
    }

    /// POST the job's callback as an admin (no secret/nonce needed).
    async fn callback(&self, status: &str, success: bool) -> Result<StatusCode> {
        let request: JobCallbackRequest = serde_json::from_value(serde_json::json!({
            "job_id": self.job_id,
            "status": status,
            "result": { "success": success, "files_transferred": 1, "total_bytes": 10 },
        }))
        .unwrap();
        job_callback(
            State(self.state.clone()),
            Extension(JobCaller::Admin {
                subject: "tester".into(),
            }),
            axum::http::HeaderMap::new(),
            Json(request),
        )
        .await
        .map(|(status, _)| status)
    }

    /// POST a `failed` callback carrying the worker's error code.
    async fn failed_with_code(&self, code: &str, message: &str) -> Result<StatusCode> {
        let request: JobCallbackRequest = serde_json::from_value(serde_json::json!({
            "job_id": self.job_id,
            "status": "failed",
            "result": {
                "success": false, "files_transferred": 0, "total_bytes": 0,
                "error": { "code": code, "message": message },
            },
        }))
        .unwrap();
        job_callback(
            State(self.state.clone()),
            Extension(JobCaller::Admin {
                subject: "tester".into(),
            }),
            axum::http::HeaderMap::new(),
            Json(request),
        )
        .await
        .map(|(status, _)| status)
    }

    /// Pretend the cancel was requested `secs` seconds ago.
    async fn age_cancel_request(&self, secs: i64) {
        let at = chrono::Utc::now() - chrono::Duration::seconds(secs);
        citadel::db::jobs_collection(&self.client, &self.config)
            .update_one(
                doc! { "job_id": &self.job_id },
                doc! { "$set": { "cancel_requested_at": at.to_rfc3339() } },
            )
            .await
            .unwrap();
    }

    /// Pretend the job was created `secs` seconds ago.
    async fn age_job(&self, secs: i64) {
        let at = chrono::Utc::now() - chrono::Duration::seconds(secs);
        citadel::db::jobs_collection(&self.client, &self.config)
            .update_one(
                doc! { "job_id": &self.job_id },
                doc! { "$set": { "created_at": at.to_rfc3339() } },
            )
            .await
            .unwrap();
    }

    async fn poll_once(&self) {
        JobStatusPoller::new(self.state.clone())
            .poll_once()
            .await
            .unwrap();
    }

    async fn drop_db(self) {
        self.client
            .database(&self.config.mongodb_database)
            .drop()
            .await
            .ok();
    }
}

/// A running job: 202, `cancelling` with the request time, executor asked to
/// stop it, and Barbican not told yet (the job's callback decides).
#[tokio::test]
async fn test_cancel_running_job_is_a_request() {
    let f = Fixture::new(JobStatus::Running, false).await;

    assert_eq!(f.cancel(&["admin"]).await.unwrap(), StatusCode::ACCEPTED);

    let job = f.job().await;
    assert_eq!(job.status, JobStatus::Cancelling);
    assert!(job.cancel_requested_at.is_some());
    assert_eq!(*f.executor.cancels.lock().unwrap(), vec![f.job_id.clone()]);
    assert!(f.barbican.calls().is_empty());
    // Still counts toward the queue: the work may still be running.
    assert_eq!(
        count_in_flight_jobs(&f.state, "publish_inbox")
            .await
            .unwrap(),
        1
    );
    f.drop_db().await;
}

/// Only admins, and only running jobs.
#[tokio::test]
async fn test_cancel_rejections() {
    let f = Fixture::new(JobStatus::Running, false).await;
    assert!(matches!(
        f.cancel(&["write"]).await,
        Err(AppError::Forbidden(_))
    ));
    f.drop_db().await;

    for status in [
        JobStatus::Queued,
        JobStatus::Cancelling,
        JobStatus::Completed,
        JobStatus::Failed,
        JobStatus::Cancelled,
    ] {
        let f = Fixture::new(status.clone(), false).await;
        assert!(
            matches!(f.cancel(&["admin"]).await, Err(AppError::Conflict(_))),
            "{status:?}"
        );
        assert!(f.executor.cancels.lock().unwrap().is_empty());
        f.drop_db().await;
    }
}

/// The executor fails to stop the job: 502, and the job stays `cancelling`
/// so the poller retries (it used to be stuck in `cancelling` for good).
#[tokio::test]
async fn test_cancel_executor_failure_leaves_request_for_poller() {
    let f = Fixture::new(JobStatus::Running, true).await;
    assert!(matches!(
        f.cancel(&["admin"]).await,
        Err(AppError::BadGateway(_))
    ));
    assert_eq!(f.job().await.status, JobStatus::Cancelling);
    f.drop_db().await;
}

/// The job reports `cancelled` after the request: job `cancelled`, inbox
/// `failed` via `publish_failure(cancelled)`.
#[tokio::test]
async fn test_cancelled_callback_finishes_cancel() {
    let f = Fixture::new(JobStatus::Running, false).await;
    f.cancel(&["admin"]).await.unwrap();

    assert_eq!(
        f.callback("interrupted", false).await.unwrap(),
        StatusCode::OK
    );

    assert_eq!(f.job().await.status, JobStatus::Cancelled);
    assert_eq!(
        f.barbican.calls(),
        vec![("publish_failure".to_string(), "cancelled".to_string())]
    );
    assert_eq!(
        count_in_flight_jobs(&f.state, "publish_inbox")
            .await
            .unwrap(),
        0
    );
    f.drop_db().await;
}

/// The transfer committed before it saw the cancel: the `completed`
/// callback still wins, so the published data is recorded.
#[tokio::test]
async fn test_completed_callback_during_cancel_wins() {
    let f = Fixture::new(JobStatus::Running, false).await;
    f.cancel(&["admin"]).await.unwrap();

    f.callback("completed", true).await.unwrap();

    assert_eq!(f.job().await.status, JobStatus::Completed);
    assert_eq!(
        f.barbican.calls(),
        vec![("publish_complete".to_string(), String::new())]
    );
    f.drop_db().await;
}

/// B16: SIGTERM without a cancel request means the cluster stopped the pod
/// (drain, eviction, preemption). Not final: the job stays `running` for the
/// replacement pod, and the interruption is recorded.
#[tokio::test]
async fn test_interrupted_without_request_keeps_job_running() {
    let f = Fixture::new(JobStatus::Running, false).await;

    f.callback("interrupted", false).await.unwrap();

    let job = f.job().await;
    assert_eq!(job.status, JobStatus::Running);
    assert_eq!(
        job.errors
            .iter()
            .filter(|e| e.code == "interrupted")
            .count(),
        1
    );
    assert!(f.barbican.calls().is_empty());
    assert!(f.executor.cancels.lock().unwrap().is_empty());
    f.drop_db().await;
}

/// B16: the fourth interruption (limit 3) ends the job: the executor removes
/// it (no more replacement pods) and Barbican gets `too_many_interruptions`.
#[tokio::test]
async fn test_too_many_interruptions_fail_the_job() {
    let f = Fixture::new(JobStatus::Running, false).await;

    for _ in 0..3 {
        f.callback("interrupted", false).await.unwrap();
    }
    assert_eq!(f.job().await.status, JobStatus::Running);

    f.callback("interrupted", false).await.unwrap();

    let job = f.job().await;
    assert_eq!(job.status, JobStatus::Failed);
    assert!(
        job.errors
            .iter()
            .any(|e| e.code == "too_many_interruptions")
    );
    assert_eq!(*f.executor.cancels.lock().unwrap(), vec![f.job_id.clone()]);
    assert_eq!(
        f.barbican.calls(),
        vec![(
            "publish_failure".to_string(),
            "too_many_interruptions".to_string()
        )]
    );
    f.drop_db().await;
}

/// F11: a run that fails with a known worker code (here from the
/// take-ownership step) records that code on the job, and Barbican gets it
/// as the inbox's failure code instead of the generic `publish_failed`.
#[tokio::test]
async fn test_worker_failure_code_reaches_barbican() {
    let f = Fixture::new(JobStatus::Running, false).await;
    f.failed_with_code("foreign_owner", "x is owned by uid 7")
        .await
        .unwrap();

    let job = f.job().await;
    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(job.errors.len(), 1);
    assert_eq!(job.errors[0].code, "foreign_owner");
    assert_eq!(job.errors[0].message, "x is owned by uid 7");
    assert_eq!(
        f.barbican.calls(),
        vec![("publish_failure".to_string(), "foreign_owner".to_string())]
    );
    f.drop_db().await;
}

/// An unknown worker code is recorded on the job, but Barbican gets the
/// generic code.
#[tokio::test]
async fn test_unknown_worker_failure_code_is_not_forwarded() {
    let f = Fixture::new(JobStatus::Running, false).await;
    f.failed_with_code("made_up", "m").await.unwrap();

    assert_eq!(f.job().await.errors[0].code, "made_up");
    assert_eq!(
        f.barbican.calls(),
        vec![("publish_failure".to_string(), "publish_failed".to_string())]
    );
    f.drop_db().await;
}

/// If removing the job fails at the limit, it is left `cancelling` for the
/// poller, which keeps the `too_many_interruptions` reason.
#[tokio::test]
async fn test_too_many_interruptions_with_executor_failure_goes_through_poller() {
    let f = Fixture::new(JobStatus::Running, true).await;
    for _ in 0..4 {
        f.callback("interrupted", false).await.unwrap();
    }
    assert_eq!(f.job().await.status, JobStatus::Cancelling);
    f.drop_db().await;
}

/// No callback within the grace period: the poller stops the job again,
/// marks it `cancelled` and tells Barbican; within the grace period it waits.
#[tokio::test]
async fn test_poller_finishes_unreported_cancel() {
    let f = Fixture::new(JobStatus::Running, false).await;
    f.cancel(&["admin"]).await.unwrap();

    // Within the grace period: nothing happens.
    f.poll_once().await;
    assert_eq!(f.job().await.status, JobStatus::Cancelling);
    assert!(f.barbican.calls().is_empty());

    // Past it: finished.
    f.age_cancel_request(61).await;
    f.poll_once().await;

    let job = f.job().await;
    assert_eq!(job.status, JobStatus::Cancelled);
    assert!(job.errors.iter().any(|e| e.code == "cancelled"));
    assert_eq!(f.executor.cancels.lock().unwrap().len(), 2);
    assert!(
        f.barbican
            .calls()
            .contains(&("publish_failure".to_string(), "cancelled".to_string())),
        "{:?}",
        f.barbican.calls()
    );
    assert_eq!(
        count_in_flight_jobs(&f.state, "publish_inbox")
            .await
            .unwrap(),
        0
    );
    f.drop_db().await;
}

/// If stopping the job still fails, the poller does not finish the cancel:
/// the work may still be running.
#[tokio::test]
async fn test_poller_waits_while_executor_cannot_stop_job() {
    let f = Fixture::new(JobStatus::Running, true).await;
    let _ = f.cancel(&["admin"]).await;
    f.age_cancel_request(61).await;

    f.poll_once().await;

    assert_eq!(f.job().await.status, JobStatus::Cancelling);
    assert!(f.barbican.calls().is_empty());
    f.drop_db().await;
}

/// A job stuck in `queued` (older than `STALE_QUEUED_AFTER_SECS`) can be
/// cancelled like a running one; a fresh one still gets 409 (see
/// `test_cancel_rejections`).
#[tokio::test]
async fn test_cancel_stale_queued_job() {
    use citadel::handlers::job_start::STALE_QUEUED_AFTER_SECS;
    let f = Fixture::new(JobStatus::Queued, false).await;
    f.age_job(STALE_QUEUED_AFTER_SECS + 1).await;

    assert_eq!(f.cancel(&["admin"]).await.unwrap(), StatusCode::ACCEPTED);

    assert_eq!(f.job().await.status, JobStatus::Cancelling);
    assert_eq!(*f.executor.cancels.lock().unwrap(), vec![f.job_id.clone()]);
    f.drop_db().await;
}

/// The poller cancels a stuck `queued` job by itself (it used to wait for
/// the 24 h timeout), then finishes it after the grace period.
#[tokio::test]
async fn test_poller_cancels_stale_queued_job() {
    use citadel::handlers::job_start::STALE_QUEUED_AFTER_SECS;
    let f = Fixture::new(JobStatus::Queued, false).await;

    // Fresh: left alone (the start sequence may still be running).
    f.poll_once().await;
    assert_eq!(f.job().await.status, JobStatus::Queued);
    assert!(f.executor.cancels.lock().unwrap().is_empty());

    // Stale: moved to `cancelling` and the executor is asked to stop it.
    f.age_job(STALE_QUEUED_AFTER_SECS + 1).await;
    f.poll_once().await;
    let job = f.job().await;
    assert_eq!(job.status, JobStatus::Cancelling);
    assert!(job.errors.iter().any(|e| e.code == "stale_queued"));
    assert_eq!(f.executor.cancels.lock().unwrap().len(), 1);
    assert!(f.barbican.calls().is_empty());

    // After the grace period with no callback: finished, Barbican told.
    f.age_cancel_request(61).await;
    f.poll_once().await;
    assert_eq!(f.job().await.status, JobStatus::Cancelled);
    assert!(
        f.barbican
            .calls()
            .contains(&("publish_failure".to_string(), "cancelled".to_string()))
    );
    assert_eq!(
        count_in_flight_jobs(&f.state, "publish_inbox")
            .await
            .unwrap(),
        0
    );
    f.drop_db().await;
}
