//! End-to-end inbox ownership (DESIGN_GOALS F11): real tokens through
//! Barbican and Citadel. The owner comes from the token; other users get
//! 404 and see none of it; admins see and act on everything.
//!
//! (Filesystem ownership is off here: the harness runs unprivileged, so
//! Citadel's `CITADEL_INBOX_OWNERSHIP` is `off`. The chown paths are unit-
//! and process-tested in the `citadel` crate.)
//!
//! Run with: `cargo test -p e2e --features integration-tests` (needs MongoDB).

#![cfg(feature = "integration-tests")]

mod support;

use reqwest::{Method, StatusCode};
use support::{E2E_USER, E2E_USER_ID, Harness, Options};

#[tokio::test]
async fn test_inbox_belongs_to_its_creator() {
    let h = Harness::start(Options::default()).await;
    let id = h.create_ready_inbox("mine").await;

    let inbox = h.inbox(&id).await;
    assert_eq!(inbox["owner"]["username"], E2E_USER, "{inbox}");
    assert_eq!(inbox["owner"]["uid"], E2E_USER_ID, "{inbox}");
    assert_eq!(inbox["owner"]["gid"], E2E_USER_ID, "{inbox}");

    // Another user: the inbox does not exist for them.
    let bob = h.token_for("bob", 6000, &["read", "write"]);
    for (method, path) in [
        (Method::GET, format!("/api/v1/inbox/{id}")),
        (Method::POST, format!("/api/v1/inbox/{id}/publish")),
        (Method::DELETE, format!("/api/v1/inbox/{id}")),
    ] {
        let (status, body) = h.barbican_as(&bob, method.clone(), &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
        assert_eq!(body["error"], "inbox_not_found");
    }
    // Their actions changed nothing, and Citadel never saw a job.
    assert_eq!(h.inbox(&id).await["status"], "ready");
    assert_eq!(h.job_count(&id).await, 0);

    // Their list is empty; asking for someone else's is forbidden.
    let (status, body) = h
        .barbican_as(&bob, Method::GET, "/api/v1/inbox", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 0, "{body}");
    let (status, _) = h
        .barbican_as(
            &bob,
            Method::GET,
            &format!("/api/v1/inbox?owner={E2E_USER}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The owner sees it in their list.
    let (_, body) = h.barbican(Method::GET, "/api/v1/inbox", None).await;
    assert_eq!(body["total"], 1, "{body}");

    // An admin sees it, can filter by owner, and can act on it.
    let admin = h.token_for("an-admin", 7000, &["admin"]);
    let (status, _) = h
        .barbican_as(&admin, Method::GET, &format!("/api/v1/inbox/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = h
        .barbican_as(
            &admin,
            Method::GET,
            &format!("/api/v1/inbox?owner={E2E_USER}"),
            None,
        )
        .await;
    assert_eq!(body["total"], 1, "{body}");
    let (status, body) = h
        .barbican_as(&admin, Method::DELETE, &format!("/api/v1/inbox/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    h.cleanup().await;
}

/// A token without POSIX ids (e.g. no LDAP mapper) cannot create inboxes.
#[tokio::test]
async fn test_create_needs_an_identity() {
    let h = Harness::start(Options::default()).await;
    let low_uid = h.token_for("sys", 10, &["write"]);
    let (status, body) = h
        .barbican_as(
            &low_uid,
            Method::POST,
            "/api/v1/inbox",
            Some(serde_json::json!({"name": "x", "size": 1, "warehouse_path": "/w/x"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("below the minimum"),
        "{body}"
    );
    h.cleanup().await;
}
