//! Integration test (MongoDB): an inbox whose create failed can be deleted
//! (REVIEW.md rev. 2, B17).
//!
//! Run with: `cargo test -p citadel --test delete --features integration-tests`

#![cfg(feature = "integration-tests")]

mod support;

use std::sync::{Arc, Mutex};

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use mongodb::bson::oid::ObjectId;

use citadel::error::Result;
use citadel::handlers::delete_inbox::delete_inbox;
use citadel::jobs::executor::JobExecutor;
use citadel::jobs::types::{ExecutorJobState, JobType};
use citadel::models::JobDB;
use support::{RecordingTransitioner, citadel_claims, fresh_db};

/// Records submitted jobs and accepts them.
#[derive(Default)]
struct AcceptingExecutor {
    submitted: Mutex<Vec<JobDB>>,
}

#[async_trait::async_trait]
impl JobExecutor for AcceptingExecutor {
    async fn submit(&self, job: &JobDB) -> Result<String> {
        self.submitted.lock().unwrap().push(job.clone());
        Ok(format!("exec-{}", job.job_id))
    }
    async fn cancel(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn status(&self, _: &str) -> Result<ExecutorJobState> {
        Ok(ExecutorJobState::Running)
    }
}

/// A `failed` inbox with no `inbox_path` (its create failed) used to get
/// 422 forever. Now the delete starts: Barbican `delete/start`, and a delete
/// job for that inbox is submitted (it removes `{inbox_base}/{id}`, or
/// finds it already gone).
#[tokio::test]
async fn test_delete_inbox_whose_create_failed() {
    let (client, config) = fresh_db("citadel_delete").await;
    let inbox_id = ObjectId::new();
    let mut inbox =
        common::test_utils::create_test_inbox_with_status("f", 0, common::InboxStatus::Failed);
    inbox.id = Some(inbox_id);
    inbox.inbox_path = None;
    citadel::db::inboxes_collection(&client, &config)
        .insert_one(&inbox)
        .await
        .unwrap();

    let barbican = Arc::new(RecordingTransitioner::default());
    let executor = Arc::new(AcceptingExecutor::default());
    let state = support::app_state(&config, &client, barbican.clone(), executor.clone());

    let (status, _) = delete_inbox(
        State(state),
        Extension(citadel_claims(&["write"])),
        Path(inbox_id.to_hex()),
    )
    .await
    .expect("delete of a create-failed inbox must start");

    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        barbican.calls(),
        vec![("delete_start".to_string(), String::new())]
    );
    let submitted = executor.submitted.lock().unwrap().clone();
    assert_eq!(submitted.len(), 1);
    assert!(matches!(
        submitted[0].job_type,
        JobType::DeleteInbox { inbox_id: id, owner_uid } if id == inbox_id && owner_uid == Some(common::test_utils::TEST_OWNER_ID)
    ));

    client.database(&config.mongodb_database).drop().await.ok();
}
