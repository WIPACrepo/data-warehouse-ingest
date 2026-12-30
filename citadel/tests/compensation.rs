//! Integration tests (MongoDB) for failed publishes:
//! - executor submission fails → Barbican `publish_failure` is called and the
//!   job is marked failed (leaves the in-flight quota);
//! - Barbican definitely rejects `*_start` (404/409/422) → the queued job row
//!   is removed and Barbican's error is passed through;
//! - `*_start` fails ambiguously (5xx/transport) → the job is kept, marked
//!   failed, and `*_failure` is called.
//!
//! Run with: `cargo test -p citadel --test compensation --features integration-tests`

#![cfg(feature = "integration-tests")]

mod support;

use std::sync::Arc;

use axum::extract::{Extension, Path, State};
use mongodb::bson::{doc, oid::ObjectId};

use citadel::AppState;
use citadel::config::CitadelConfig;
use citadel::error::{AppError, Result};
use citadel::handlers::compensate::codes;
use citadel::handlers::delete_inbox::delete_inbox;
use citadel::handlers::publish_inbox::{count_in_flight_jobs, publish_inbox};
use citadel::jobs::executor::JobExecutor;
use citadel::jobs::types::ExecutorJobState;
use citadel::models::JobDB;
use common::Claims;
use support::RecordingTransitioner;

/// Executor whose submissions always fail.
struct FailingExecutor;

#[async_trait::async_trait]
impl JobExecutor for FailingExecutor {
    async fn submit(&self, _: &JobDB, _: &str) -> Result<String> {
        Err(AppError::K8sApiError("simulated submit failure".into()))
    }
    async fn cancel(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn status(&self, _: &str) -> Result<ExecutorJobState> {
        Err(AppError::K8sApiError("unused".into()))
    }
}

fn writer_claims() -> Claims {
    support::citadel_claims(&["write"])
}

/// Fresh database with one created inbox; returns the state, inbox id and client.
async fn setup(
    transitioner: Arc<RecordingTransitioner>,
) -> (AppState, ObjectId, mongodb::Client, CitadelConfig) {
    let config = CitadelConfig {
        mongodb_database: format!("citadel_compensation_{}", ObjectId::new()),
        ..CitadelConfig::from_env().unwrap_or_default()
    };
    let client = common::db_setup(&config.mongodb_uri, &config.mongodb_database)
        .await
        .expect("Failed to connect to MongoDB");

    // An inbox that has been created (has an inbox_path).
    let inbox_id = ObjectId::new();
    let mut inbox = common::test_utils::create_test_inbox_with_id(inbox_id, "comp", 0);
    inbox.inbox_path = Some("/data/inboxes/comp".into());
    citadel::db::inboxes_collection(&client, &config)
        .insert_one(&inbox)
        .await
        .unwrap();

    let auth_cfg =
        common::AuthConfig::from_lookup("CITADEL", common::test_utils::testing_mode_lookup)
            .unwrap();
    let state = AppState {
        config: Arc::new(config.clone()),
        auth_state: common::build_auth_state(&auth_cfg, "citadel"),
        storage_manager: Arc::new(citadel::storage::manager::StorageManager::new(&config)),
        barbican_client: transitioner.clone(),
        executor: Arc::new(FailingExecutor),
        catalog_notifier: Arc::new(citadel::integrations::catalog::NoOpCatalogNotifier),
        lta_notifier: Arc::new(citadel::integrations::lta::NoOpLtaNotifier),
        metrics: Arc::new(citadel::metrics::CitadelMetrics::new().unwrap()),
        db_client: Arc::new(client.clone()),
        // Loaded, so the start reaches the (failing) executor: job keys are
        // derived from it before `submit`.
        callback_secret: Arc::new(tokio::sync::RwLock::new(Some("s".into()))),
    };

    (state, inbox_id, client, config)
}

#[tokio::test]
async fn test_publish_submit_failure_is_compensated() {
    let transitioner = Arc::new(RecordingTransitioner::default());
    let (state, inbox_id, client, config) = setup(transitioner.clone()).await;

    let result = publish_inbox(
        State(state.clone()),
        Extension(writer_claims()),
        Path(inbox_id.to_hex()),
    )
    .await;

    // The original error is returned.
    assert!(matches!(result, Err(AppError::K8sApiError(_))));

    // Barbican saw publish_start then publish_failure(executor_error).
    let calls = transitioner.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            ("publish_start".to_string(), String::new()),
            (
                "publish_failure".to_string(),
                codes::EXECUTOR_ERROR.to_string()
            ),
        ]
    );

    // The job is failed and no longer counts toward the quota.
    assert_eq!(
        count_in_flight_jobs(&state, "publish_inbox").await.unwrap(),
        0
    );
    let job = citadel::db::jobs_collection(&client, &config)
        .find_one(doc! { "inbox_id": inbox_id })
        .await
        .unwrap()
        .expect("job document");
    assert_eq!(job.status, citadel::jobs::types::JobStatus::Failed);

    // The job carries the inbox's warehouse_path as its destination.
    match job.job_type {
        citadel::jobs::types::JobType::PublishInbox { warehouse_path, .. } => {
            assert_eq!(warehouse_path, "/test/warehouse/comp")
        }
        other => panic!("expected a publish job, got {other:?}"),
    }

    client.database(&config.mongodb_database).drop().await.ok();
}

/// An inbox whose warehouse_path could leave the warehouse is refused
/// with 400 before any job row or Barbican call.
#[tokio::test]
async fn test_publish_rejects_unsafe_warehouse_path() {
    let transitioner = Arc::new(RecordingTransitioner::default());
    let (state, inbox_id, client, config) = setup(transitioner.clone()).await;
    citadel::db::inboxes_collection(&client, &config)
        .update_one(
            doc! { "_id": inbox_id },
            doc! { "$set": { "warehouse_path": "/exp/../../etc" } },
        )
        .await
        .unwrap();

    let result = publish_inbox(
        State(state.clone()),
        Extension(writer_claims()),
        Path(inbox_id.to_hex()),
    )
    .await;

    assert!(
        matches!(result, Err(AppError::InvalidPublishParameters(_))),
        "{:?}",
        result.err()
    );
    assert!(transitioner.calls.lock().unwrap().is_empty());
    let jobs = citadel::db::jobs_collection(&client, &config)
        .count_documents(doc! { "inbox_id": inbox_id })
        .await
        .unwrap();
    assert_eq!(jobs, 0);

    client.database(&config.mongodb_database).drop().await.ok();
}

#[tokio::test]
async fn test_publish_start_failure_removes_queued_job() {
    let transitioner = Arc::new(RecordingTransitioner {
        start_error: Some(|| AppError::Conflict("simulated start rejection".into())),
        ..RecordingTransitioner::default()
    });
    let (state, inbox_id, client, config) = setup(transitioner.clone()).await;

    let result = publish_inbox(
        State(state.clone()),
        Extension(writer_claims()),
        Path(inbox_id.to_hex()),
    )
    .await;
    assert!(matches!(result, Err(AppError::Conflict(_))));

    // No failure transition (the inbox never left its state) ...
    let calls = transitioner.calls.lock().unwrap().clone();
    assert_eq!(calls, vec![("publish_start".to_string(), String::new())]);
    // ... and the queued job row is gone, so it cannot leak quota.
    assert_eq!(
        count_in_flight_jobs(&state, "publish_inbox").await.unwrap(),
        0
    );
    let job = citadel::db::jobs_collection(&client, &config)
        .find_one(doc! { "inbox_id": inbox_id })
        .await
        .unwrap();
    assert!(job.is_none());

    client.database(&config.mongodb_database).drop().await.ok();
}

/// Which handler a table-driven test drives.
#[derive(Clone, Copy, Debug)]
enum Op {
    Publish,
    Delete,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Publish => "publish",
            Op::Delete => "delete",
        }
    }
    fn type_tag(self) -> &'static str {
        match self {
            Op::Publish => "publish_inbox",
            Op::Delete => "delete_inbox",
        }
    }
    async fn call(self, state: &AppState, inbox_id: ObjectId) -> Result<()> {
        let claims = Extension(writer_claims());
        let path = Path(inbox_id.to_hex());
        match self {
            Op::Publish => publish_inbox(State(state.clone()), claims, path)
                .await
                .map(|_| ()),
            Op::Delete => delete_inbox(State(state.clone()), claims, path)
                .await
                .map(|_| ()),
        }
    }
}

/// Barbican 422/404 on `*_start` is passed through unchanged (so Barbican's
/// own caller can see it, D-B1.2), and the job row is removed.
#[tokio::test]
async fn test_start_definite_rejection_passes_status_through() {
    let rejections: [fn() -> AppError; 2] = [
        || AppError::InvalidStateTransition("not ready".into()),
        || AppError::InboxNotFound("gone".into()),
    ];
    for op in [Op::Publish, Op::Delete] {
        for make_err in rejections {
            let transitioner = Arc::new(RecordingTransitioner {
                start_error: Some(make_err),
                ..RecordingTransitioner::default()
            });
            let (state, inbox_id, client, config) = setup(transitioner.clone()).await;

            let err = op.call(&state, inbox_id).await.unwrap_err();
            assert_eq!(
                std::mem::discriminant(&err),
                std::mem::discriminant(&make_err()),
                "{op:?}: {err:?}"
            );

            let calls = transitioner.calls.lock().unwrap().clone();
            assert_eq!(
                calls,
                vec![(format!("{}_start", op.name()), String::new())],
                "{op:?}: no failure transition after a definite rejection"
            );
            let job = citadel::db::jobs_collection(&client, &config)
                .find_one(doc! { "inbox_id": inbox_id })
                .await
                .unwrap();
            assert!(job.is_none(), "{op:?}: job row must be rolled back");

            client.database(&config.mongodb_database).drop().await.ok();
        }
    }
}

/// An ambiguous `*_start` failure (5xx/transport → `BadGateway`) may have
/// committed: keep the job, mark it failed, and call `*_failure`.
#[tokio::test]
async fn test_start_ambiguous_failure_is_compensated_not_rolled_back() {
    for op in [Op::Publish, Op::Delete] {
        let transitioner = Arc::new(RecordingTransitioner {
            start_error: Some(|| AppError::BadGateway("Request failed: timeout".into())),
            ..RecordingTransitioner::default()
        });
        let (state, inbox_id, client, config) = setup(transitioner.clone()).await;

        let err = op.call(&state, inbox_id).await.unwrap_err();
        assert!(matches!(err, AppError::BadGateway(_)), "{op:?}: {err:?}");

        let calls = transitioner.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                (format!("{}_start", op.name()), String::new()),
                (
                    format!("{}_failure", op.name()),
                    codes::BARBICAN_ERROR.to_string()
                ),
            ],
            "{op:?}"
        );
        let job = citadel::db::jobs_collection(&client, &config)
            .find_one(doc! { "inbox_id": inbox_id })
            .await
            .unwrap()
            .expect("job row must be kept");
        assert_eq!(
            job.status,
            citadel::jobs::types::JobStatus::Failed,
            "{op:?}"
        );
        assert_eq!(
            count_in_flight_jobs(&state, op.type_tag()).await.unwrap(),
            0,
            "{op:?}: failed job leaves the quota"
        );

        client.database(&config.mongodb_database).drop().await.ok();
    }
}
