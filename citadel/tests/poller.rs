//! Integration tests (MongoDB) for the job-status poller's handling of
//! missed callbacks and Barbican self-heal.
//!
//! Run with: `cargo test -p citadel --test poller --features integration-tests`

#![cfg(feature = "integration-tests")]

mod support;

use std::sync::{Arc, Mutex};

use mongodb::bson::{doc, oid::ObjectId};

use citadel::AppState;
use citadel::config::CitadelConfig;
use citadel::error::{AppError, Result};
use citadel::jobs::executor::JobExecutor;
use citadel::jobs::types::{ExecutorJobState, JobProgress, JobStatus, JobType};
use citadel::models::JobDB;
use citadel::polling::job_status::JobStatusPoller;
use support::{RecordingTransitioner, fresh_db};

/// Executor whose `status` is fixed by the test.
struct FixedStatus(Mutex<ExecutorJobState>);

#[async_trait::async_trait]
impl JobExecutor for FixedStatus {
    async fn submit(&self, _: &JobDB, _: &str) -> Result<String> {
        Err(AppError::InternalError("unused".into()))
    }
    async fn cancel(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn status(&self, _: &str) -> Result<ExecutorJobState> {
        Ok(*self.0.lock().unwrap())
    }
}

struct Fixture {
    state: AppState,
    barbican: Arc<RecordingTransitioner>,
    client: mongodb::Client,
    config: CitadelConfig,
    job: JobDB,
    _storage: tempfile::TempDir,
}

impl Fixture {
    /// A `publishing` inbox driven by one publish job in `status`, with
    /// inbox/protected storage in a temporary directory.
    async fn new(
        status: JobStatus,
        executor_state: ExecutorJobState,
        barbican: RecordingTransitioner,
    ) -> Self {
        let storage = tempfile::tempdir().unwrap();
        let (client, mut config) = fresh_db("citadel_poller").await;
        config.inbox_base_path = storage.path().join("inboxes");
        config.destinations = [("warehouse".to_string(), storage.path().join("protected"))].into();
        std::fs::create_dir_all(&config.destinations["warehouse"]).unwrap();

        let inbox_id = ObjectId::new();
        let job_id = format!("job-{}", ObjectId::new());
        let mut inbox = common::test_utils::create_test_inbox_with_status(
            "poller",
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
            job_id,
            inbox_id,
            JobType::PublishInbox {
                inbox_id,
                notify_catalog: false,
                notify_lta: false,
                warehouse_path: "/exp/run1".into(),
                owner_uid: Some(5000),
                declared_size: None,
                destination: "warehouse".to_string(),
            },
            "mock",
        );
        job.status = status;
        job.progress = Some(JobProgress {
            processed_files: 7,
            processed_bytes: 70,
            ..Default::default()
        });
        citadel::db::jobs_collection(&client, &config)
            .insert_one(&job)
            .await
            .unwrap();

        let barbican = Arc::new(barbican);
        let state = support::app_state(
            &config,
            &client,
            barbican.clone(),
            Arc::new(FixedStatus(Mutex::new(executor_state))),
        );
        Self {
            state,
            barbican,
            client,
            config,
            job,
            _storage: storage,
        }
    }

    /// Make the publish destination exist, as a committed transfer leaves it.
    fn commit_destination(&self) {
        std::fs::create_dir_all(self.config.destinations["warehouse"].join("exp/run1")).unwrap();
    }

    async fn stored(&self) -> JobDB {
        citadel::db::jobs_collection(&self.client, &self.config)
            .find_one(doc! { "job_id": &self.job.job_id })
            .await
            .unwrap()
            .expect("job")
    }

    async fn set(&self, update: mongodb::bson::Document) {
        citadel::db::jobs_collection(&self.client, &self.config)
            .update_one(doc! { "job_id": &self.job.job_id }, doc! { "$set": update })
            .await
            .unwrap();
    }

    async fn poll(&self) {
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

fn call(method: &str, code: &str) -> (String, String) {
    (method.to_string(), code.to_string())
}

/// The executor reports success but the callback was missed. The job
/// is completed (counts from the last progress report) and Barbican gets
/// `publish_complete`; it used to be marked failed.
#[tokio::test]
async fn test_missed_callback_success_is_completed() {
    let f = Fixture::new(
        JobStatus::Running,
        ExecutorJobState::Succeeded,
        RecordingTransitioner::default(),
    )
    .await;

    f.poll().await;

    let job = f.stored().await;
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.result.as_ref().map(|r| r.files_transferred), Some(7));
    assert!(job.barbican_synced_at.is_some());
    assert_eq!(f.barbican.calls(), vec![call("publish_complete", "")]);
    f.drop_db().await;
}

#[tokio::test]
async fn test_missed_callback_failure_is_failed() {
    let f = Fixture::new(
        JobStatus::Running,
        ExecutorJobState::Failed,
        RecordingTransitioner::default(),
    )
    .await;

    f.poll().await;

    let job = f.stored().await;
    assert_eq!(job.status, JobStatus::Failed);
    assert!(
        job.errors
            .iter()
            .any(|e| e.code == "job_failed_no_callback")
    );
    assert_eq!(
        f.barbican.calls(),
        vec![call("publish_failure", "publish_failed")]
    );
    f.drop_db().await;
}

/// The executor no longer knows the job (K8s TTL / restart): storage
/// decides. Destination present → completed.
#[tokio::test]
async fn test_not_found_with_committed_destination_is_completed() {
    let f = Fixture::new(
        JobStatus::Running,
        ExecutorJobState::NotFound,
        RecordingTransitioner::default(),
    )
    .await;
    f.commit_destination();

    f.poll().await;

    assert_eq!(f.stored().await.status, JobStatus::Completed);
    assert_eq!(f.barbican.calls(), vec![call("publish_complete", "")]);
    f.drop_db().await;
}

#[tokio::test]
async fn test_not_found_without_destination_is_failed() {
    let f = Fixture::new(
        JobStatus::Running,
        ExecutorJobState::NotFound,
        RecordingTransitioner::default(),
    )
    .await;

    f.poll().await;

    let job = f.stored().await;
    assert_eq!(job.status, JobStatus::Failed);
    assert!(job.errors.iter().any(|e| e.code == "job_lost"));
    assert_eq!(
        f.barbican.calls(),
        vec![call("publish_failure", "publish_failed")]
    );
    f.drop_db().await;
}

/// A running job is left alone.
#[tokio::test]
async fn test_running_job_is_untouched() {
    let f = Fixture::new(
        JobStatus::Running,
        ExecutorJobState::Running,
        RecordingTransitioner::default(),
    )
    .await;

    f.poll().await;

    assert_eq!(f.stored().await.status, JobStatus::Running);
    assert!(f.barbican.calls().is_empty());
    f.drop_db().await;
}

/// Known limit removed: a cancelled job that committed before it was
/// stopped ends `completed`, not `cancelled`.
#[tokio::test]
async fn test_unreported_cancel_that_committed_is_completed() {
    let f = Fixture::new(
        JobStatus::Cancelling,
        ExecutorJobState::NotFound,
        RecordingTransitioner::default(),
    )
    .await;
    let long_ago = chrono::Utc::now() - chrono::Duration::seconds(3600);
    f.set(doc! { "cancel_requested_at": long_ago.to_rfc3339() })
        .await;
    f.commit_destination();

    f.poll().await;

    assert_eq!(f.stored().await.status, JobStatus::Completed);
    assert_eq!(f.barbican.calls(), vec![call("publish_complete", "")]);
    f.drop_db().await;
}

/// Self-heal reads only unsynced finished jobs: a synced one is not
/// re-sent, even with the inbox still in progress.
#[tokio::test]
async fn test_synced_job_is_not_reread() {
    let f = Fixture::new(
        JobStatus::Failed,
        ExecutorJobState::NotFound,
        RecordingTransitioner::default(),
    )
    .await;
    f.set(doc! { "barbican_synced_at": chrono::Utc::now().to_rfc3339() })
        .await;

    f.poll().await;

    assert!(f.barbican.calls().is_empty());
    f.drop_db().await;
}

/// An unsynced finished job whose inbox is stuck under it is re-sent and
/// then marked synced, so the next tick does nothing.
#[tokio::test]
async fn test_self_heal_resends_once_then_marks_synced() {
    let f = Fixture::new(
        JobStatus::Failed,
        ExecutorJobState::NotFound,
        RecordingTransitioner::default(),
    )
    .await;

    f.poll().await;
    assert_eq!(
        f.barbican.calls(),
        vec![call("publish_failure", "publish_failed")]
    );
    assert!(f.stored().await.barbican_synced_at.is_some());

    f.poll().await;
    assert_eq!(f.barbican.calls().len(), 1, "synced: not re-sent");
    f.drop_db().await;
}

/// Barbican unreachable: the job stays unsynced and is retried next tick.
#[tokio::test]
async fn test_self_heal_retries_while_barbican_is_down() {
    let f = Fixture::new(
        JobStatus::Failed,
        ExecutorJobState::NotFound,
        RecordingTransitioner {
            transition_error: Some(|| AppError::BadGateway("down".into())),
            ..Default::default()
        },
    )
    .await;

    f.poll().await;
    f.poll().await;

    assert_eq!(f.barbican.calls().len(), 2);
    assert!(f.stored().await.barbican_synced_at.is_none());
    f.drop_db().await;
}

/// Nothing to heal when the inbox already left this job: marked synced
/// without a Barbican call.
#[tokio::test]
async fn test_inbox_not_in_progress_is_marked_synced() {
    let f = Fixture::new(
        JobStatus::Failed,
        ExecutorJobState::NotFound,
        RecordingTransitioner::default(),
    )
    .await;
    citadel::db::inboxes_collection(&f.client, &f.config)
        .update_one(
            doc! { "_id": f.job.inbox_id },
            doc! { "$set": { "status": "failed" } },
        )
        .await
        .unwrap();

    f.poll().await;

    assert!(f.barbican.calls().is_empty());
    assert!(f.stored().await.barbican_synced_at.is_some());
    f.drop_db().await;
}
