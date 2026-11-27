//! End-to-end: Barbican → Citadel → Barbican for create, publish and delete
//! (decisions D-B1.1–D-B1.6).
//!
//! Run with: `cargo test -p e2e --features integration-tests` (needs MongoDB;
//! `MONGODB_URI` defaults to `mongodb://localhost:27017`).

#![cfg(feature = "integration-tests")]

mod support;

use reqwest::{Method, StatusCode};
use support::{Harness, Options};

/// Publish through Barbican: 202 with Citadel's job id, the inbox is
/// `publishing` under that job (Citadel did the transition through
/// `publish/start`), and completing the job makes it `published`.
#[tokio::test]
async fn test_publish_through_barbican() {
    let h = Harness::start(Options::default()).await;
    let id = h.create_ready_inbox("pub").await;

    let (status, body) = h
        .barbican(Method::POST, &format!("/api/v1/inbox/{id}/publish"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "publish: {body}");
    let job_id = body["job_id"]
        .as_str()
        .expect("job_id in response")
        .to_string();

    // Synchronous trigger: by the time Barbican answers, Citadel has already
    // moved the inbox and submitted the job.
    let inbox = h.inbox(&id).await;
    assert_eq!(inbox["status"], "publishing", "{inbox}");
    assert_eq!(inbox["current_job_id"], job_id.as_str(), "{inbox}");
    assert_eq!(*h.executor.submitted.lock().unwrap(), vec![job_id.clone()]);

    h.complete_job(&job_id, true).await;
    h.wait_for_status(&id, "published").await;

    h.cleanup().await;
}

/// A second publish while the first is running is refused with 409, and
/// Citadel holds exactly one job for the inbox.
#[tokio::test]
async fn test_second_publish_is_conflict() {
    let h = Harness::start(Options::default()).await;
    let id = h.create_ready_inbox("dup").await;

    let (first, body) = h
        .barbican(Method::POST, &format!("/api/v1/inbox/{id}/publish"), None)
        .await;
    assert_eq!(first, StatusCode::ACCEPTED, "{body}");
    let (second, body) = h
        .barbican(Method::POST, &format!("/api/v1/inbox/{id}/publish"), None)
        .await;
    assert_eq!(second, StatusCode::CONFLICT, "{body}");
    assert_eq!(h.job_count(&id).await, 1);

    h.cleanup().await;
}

/// Citadel's queue is full: Barbican returns Citadel's 429 and the inbox stays
/// `ready` (a full queue must not burn the inbox, unlike the rejected
/// alternative in D-B1.1). No job row is left behind.
#[tokio::test]
async fn test_full_publish_queue_is_429_and_inbox_stays_ready() {
    let h = Harness::start(Options {
        publish_queue_limit: 0,
        ..Options::default()
    })
    .await;
    let id = h.create_ready_inbox("full").await;

    let (status, body) = h
        .barbican(Method::POST, &format!("/api/v1/inbox/{id}/publish"), None)
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"], "too_many_requests", "{body}");

    let inbox = h.inbox(&id).await;
    assert_eq!(inbox["status"], "ready", "{inbox}");
    assert_eq!(h.job_count(&id).await, 0);
    assert!(h.executor.submitted.lock().unwrap().is_empty());

    h.cleanup().await;
}

/// Delete through Barbican: 202 with a job id, `deleting`, then `deleted`.
#[tokio::test]
async fn test_delete_through_barbican() {
    let h = Harness::start(Options::default()).await;
    let id = h.create_ready_inbox("del").await;

    let (status, body) = h
        .barbican(Method::DELETE, &format!("/api/v1/inbox/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "delete: {body}");
    let job_id = body["job_id"]
        .as_str()
        .expect("job_id in response")
        .to_string();

    let inbox = h.inbox(&id).await;
    assert_eq!(inbox["status"], "deleting", "{inbox}");
    assert_eq!(inbox["current_job_id"], job_id.as_str(), "{inbox}");

    h.complete_job(&job_id, true).await;
    h.wait_for_status(&id, "deleted").await;

    h.cleanup().await;
}

/// A failed publish job leaves the inbox `failed`, and it can then be
/// deleted through Barbican (`Failed → Deleting` is Citadel's edge too).
#[tokio::test]
async fn test_failed_publish_then_delete() {
    let h = Harness::start(Options::default()).await;
    let id = h.create_ready_inbox("fail").await;

    let (_, body) = h
        .barbican(Method::POST, &format!("/api/v1/inbox/{id}/publish"), None)
        .await;
    let job_id = body["job_id"].as_str().unwrap().to_string();
    h.complete_job(&job_id, false).await;
    h.wait_for_status(&id, "failed").await;

    let (status, body) = h
        .barbican(Method::DELETE, &format!("/api/v1/inbox/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let inbox = h.inbox(&id).await;
    assert_eq!(inbox["status"], "deleting", "{inbox}");

    h.cleanup().await;
}

/// Warehouse path nesting (`common::warehouse` policy), through Barbican's
/// API: a path inside an open inbox's path is refused; once that inbox is
/// published, a path inside it is allowed, but its parent is refused (it
/// could never commit) and its own path stays taken.
#[tokio::test]
async fn test_warehouse_path_nesting() {
    let h = Harness::start(Options::default()).await;
    let id = h.create_ready_inbox("nest").await;
    let path = h.inbox(&id).await["warehouse_path"]
        .as_str()
        .unwrap()
        .to_string();
    let create = |p: String| {
        let h = &h;
        async move {
            h.barbican(
                Method::POST,
                "/api/v1/inbox",
                Some(serde_json::json!({ "name": "n", "size": 1, "warehouse_path": p })),
            )
            .await
        }
    };

    let (status, body) = create(format!("{path}/child")).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "inside an open inbox: {body}"
    );

    let (_, body) = h
        .barbican(Method::POST, &format!("/api/v1/inbox/{id}/publish"), None)
        .await;
    h.complete_job(body["job_id"].as_str().unwrap(), true).await;
    h.wait_for_status(&id, "published").await;

    let (status, body) = create(format!("{path}/child")).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "inside a published dataset: {body}"
    );
    let parent = path.rsplit_once('/').unwrap().0.to_string();
    let (status, body) = create(parent).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "above a published dataset: {body}"
    );
    let (status, body) = create(path.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "same path: {body}");

    h.cleanup().await;
}

/// Destinations (architecture decision 28): the same warehouse path may be
/// used in two destinations; a publish into a non-default destination
/// completes; a destination Citadel does not know (configured in Barbican
/// only) leaves the inbox `failed` at create.
#[tokio::test]
async fn test_destinations() {
    let h = Harness::start(Options::default()).await;
    let create = |destination: Option<&str>| {
        let h = &h;
        let mut body = serde_json::json!({
            "name": "d", "size": 1, "warehouse_path": "/shared/run1",
        });
        if let Some(d) = destination {
            body["destination"] = serde_json::json!(d);
        }
        async move { h.barbican(Method::POST, "/api/v1/inbox", Some(body)).await }
    };

    let (status, default) = create(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{default}");
    let (status, other) = create(Some("other")).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "same path, other destination: {other}"
    );
    let (status, body) = create(Some("other")).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "same path, same destination: {body}"
    );
    let (status, body) = create(Some("nope")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown: {body}");

    let default_id = default["inbox_id"].as_str().unwrap();
    let other_id = other["inbox_id"].as_str().unwrap();
    assert_eq!(
        h.wait_for_status(default_id, "ready").await["destination"],
        "warehouse"
    );
    assert_eq!(
        h.wait_for_status(other_id, "ready").await["destination"],
        "other"
    );

    let (_, body) = h
        .barbican(
            Method::POST,
            &format!("/api/v1/inbox/{other_id}/publish"),
            None,
        )
        .await;
    h.complete_job(body["job_id"].as_str().unwrap(), true).await;
    h.wait_for_status(other_id, "published").await;

    let (status, ghost) = create(Some("ghost")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ghost}");
    h.wait_for_status(ghost["inbox_id"].as_str().unwrap(), "failed")
        .await;

    h.cleanup().await;
}
