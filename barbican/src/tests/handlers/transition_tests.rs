//! P1.1 optimistic-locking conflict tests for the transition handlers.
//!
//! Every transition handler applies a version-conditional
//! `update_one({_id, version}, ...)`. When the store reports
//! `matched_count: 0` the inbox was modified concurrently and the handler must
//! return `409 Conflict` with `{"error":"conflict", ...}` (previously this
//! case silently succeeded). One conflict test per operation (create/publish/
//! delete start) asserting the 409 + JSON body.

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::post,
    };
    use mockall::predicate;
    use mongodb::bson::{doc, oid::ObjectId};
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tower::ServiceExt;

    use crate::handlers::transition::{
        create_progress, create_start, delete_progress, delete_start, publish_progress,
        publish_start,
    };
    use crate::test_utils::create_test_state;
    use common::test_utils::InboxBuilder;
    use common::{InboxStatus, MockInboxStore};

    /// Seed a mock store with an inbox in the given state and make the single
    /// versioned update report `matched_count: 0` (concurrent modification).
    fn seed_conflicting_store(status: InboxStatus) -> (Arc<MockInboxStore>, ObjectId) {
        let mut mock_store = MockInboxStore::new();
        let inbox_id = ObjectId::new();
        let inbox = InboxBuilder::new()
            .with_id(inbox_id)
            .with_name("conflict-inbox")
            .with_status(status.clone())
            .with_version(2)
            .build();

        mock_store
            .expect_find_one()
            .with(predicate::eq(doc! { "_id": inbox_id }))
            .times(1)
            .returning(move |_| Ok(Some(inbox.clone())));

        // matched_count = 0 => version-conditional update matched nothing.
        mock_store
            .expect_update_one()
            .with(predicate::always(), predicate::always())
            .times(1)
            .returning(|_, _| {
                let mut res = mongodb::results::UpdateResult::default();
                res.matched_count = 0;
                Ok(res)
            });

        (Arc::new(mock_store), inbox_id)
    }

    /// Extract the JSON body of a response.
    async fn response_json(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Drive a request through a single-route router and assert 409 +
    /// `{"error":"conflict"}`.
    async fn assert_conflict_response(
        store: Arc<MockInboxStore>,
        _inbox_id: ObjectId,
        route: &str,
        uri: &str,
        body: &str,
    ) {
        let state = create_test_state(store);
        let app = Router::new()
            .route(route, post(route_handler(route)))
            .with_state(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "stale-version update must yield 409 for {}",
            route
        );
        let json = response_json(response).await;
        let expected = json!({ "error": "conflict" });
        assert_eq!(
            json["error"], expected["error"],
            "expected error code 'conflict', got {:?}",
            json
        );
        assert!(
            json["message"].as_str().is_some_and(|m| !m.is_empty()),
            "conflict body must include a non-empty message: {:?}",
            json
        );
    }

    /// Map a route string to its handler fn (small helper to keep routers
    /// above compact).
    fn route_handler(route: &str) -> axum::routing::MethodRouter<Arc<crate::AppState>> {
        match route {
            "/api/v1/inbox/{id}/create/start" => post(create_start),
            "/api/v1/inbox/{id}/publish/start" => post(publish_start),
            "/api/v1/inbox/{id}/delete/start" => post(delete_start),
            "/api/v1/inbox/{id}/create/progress" => post(create_progress),
            "/api/v1/inbox/{id}/publish/progress" => post(publish_progress),
            "/api/v1/inbox/{id}/delete/progress" => post(delete_progress),
            _ => panic!("unhandled route {route}"),
        }
    }

    #[tokio::test]
    async fn test_create_start_conflict_when_version_stale() {
        let (store, inbox_id) = seed_conflicting_store(InboxStatus::Active);
        assert_conflict_response(
            store,
            inbox_id,
            "/api/v1/inbox/{id}/create/start",
            &format!("/api/v1/inbox/{}/create/start", inbox_id.to_hex()),
            r#"{"job_id":"job-1"}"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_publish_start_conflict_when_version_stale() {
        let (store, inbox_id) = seed_conflicting_store(InboxStatus::Ready);
        assert_conflict_response(
            store,
            inbox_id,
            "/api/v1/inbox/{id}/publish/start",
            &format!("/api/v1/inbox/{}/publish/start", inbox_id.to_hex()),
            r#"{"job_id":"job-2"}"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_delete_start_conflict_when_version_stale() {
        let (store, inbox_id) = seed_conflicting_store(InboxStatus::Ready);
        assert_conflict_response(
            store,
            inbox_id,
            "/api/v1/inbox/{id}/delete/start",
            &format!("/api/v1/inbox/{}/delete/start", inbox_id.to_hex()),
            r#"{"job_id":"job-3"}"#,
        )
        .await;
    }

    // -----------------------------------------------------------------------
    // `*/start` idempotency (D-B1.4, REVIEW.md B7)
    // -----------------------------------------------------------------------

    /// Seed a store with one inbox and **no** `update_one` expectation, so any
    /// write fails the test (mockall panics on an unexpected call).
    fn seed_read_only_store(
        status: InboxStatus,
        current_job_id: Option<&str>,
    ) -> (Arc<MockInboxStore>, ObjectId) {
        let mut mock_store = MockInboxStore::new();
        let inbox_id = ObjectId::new();
        let mut builder = InboxBuilder::new()
            .with_id(inbox_id)
            .with_name("replay-inbox")
            .with_status(status)
            .with_version(3);
        if let Some(job) = current_job_id {
            builder = builder.with_current_job_id(job.to_string());
        }
        let inbox = builder.build();
        mock_store
            .expect_find_one()
            .times(1)
            .returning(move |_| Ok(Some(inbox.clone())));
        (Arc::new(mock_store), inbox_id)
    }

    /// POST `{"job_id": job}` to `/api/v1/inbox/{id}/{op}/start`; return the
    /// status and JSON body.
    async fn post_start(
        store: Arc<MockInboxStore>,
        inbox_id: ObjectId,
        op: &str,
        job: &str,
    ) -> (StatusCode, Value) {
        let route = format!("/api/v1/inbox/{{id}}/{op}/start");
        let app = Router::new()
            .route(&route, route_handler(&route))
            .with_state(create_test_state(store));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/inbox/{}/{op}/start", inbox_id.to_hex()))
                    .header("Content-Type", "application/json")
                    .body(Body::from(json!({ "job_id": job }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        (status, response_json(response).await)
    }

    /// (operation, in-progress target state, a valid source state)
    const OPS: [(&str, InboxStatus, InboxStatus); 3] = [
        ("create", InboxStatus::Creating, InboxStatus::Active),
        ("publish", InboxStatus::Publishing, InboxStatus::Ready),
        ("delete", InboxStatus::Deleting, InboxStatus::Ready),
    ];

    /// Replaying `*/start` with the same `job_id` returns 200 and the inbox,
    /// and writes nothing.
    #[tokio::test]
    async fn test_start_same_job_id_is_idempotent() {
        for (op, target, _) in OPS {
            let (store, id) = seed_read_only_store(target.clone(), Some("job-7"));
            let (status, body) = post_start(store, id, op, "job-7").await;
            assert_eq!(status, StatusCode::OK, "{op}: replay must be 200");
            assert_eq!(body["current_job_id"], "job-7", "{op}: {body}");
        }
    }

    /// The target state owned by another job is a 409, not a takeover.
    #[tokio::test]
    async fn test_start_other_job_id_is_conflict() {
        for (op, target, _) in OPS {
            let (store, id) = seed_read_only_store(target.clone(), Some("job-7"));
            let (status, body) = post_start(store, id, op, "job-8").await;
            assert_eq!(status, StatusCode::CONFLICT, "{op}: {body}");
            assert_eq!(body["error"], "conflict", "{op}: {body}");
        }
    }

    /// The target state with no job recorded is also a 409: the start cannot
    /// be claimed by a job that did not perform it.
    #[tokio::test]
    async fn test_start_target_state_without_job_is_conflict() {
        for (op, target, _) in OPS {
            let (store, id) = seed_read_only_store(target.clone(), None);
            let (status, _) = post_start(store, id, op, "job-8").await;
            assert_eq!(status, StatusCode::CONFLICT, "{op}");
        }
    }

    /// A wrong source state (here: terminal `Deleted`) is still a 422.
    #[tokio::test]
    async fn test_start_wrong_source_state_is_unprocessable() {
        for (op, _, _) in OPS {
            let (store, id) = seed_read_only_store(InboxStatus::Deleted, None);
            let (status, body) = post_start(store, id, op, "job-9").await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{op}: {body}");
            assert_eq!(body["error"], "invalid_state_transition", "{op}: {body}");
        }
    }

    // -----------------------------------------------------------------------
    // Timestamp encoding in `$set` (found by the e2e tests)
    // -----------------------------------------------------------------------

    /// A partial update must store `updated_at` in the same BSON type as a
    /// full insert, or the inbox can no longer be read. The old encoding
    /// (`bson::DateTime`) reproduces the production failure.
    #[test]
    fn test_stored_datetime_round_trips_through_inboxdb() {
        use crate::handlers::transition::stored_datetime;
        use mongodb::bson::{Bson, from_document, to_document};

        let inbox = InboxBuilder::new().with_name("ts").build();
        let now = chrono::Utc::now();

        let mut doc = to_document(&inbox).unwrap();
        doc.insert("updated_at", stored_datetime(&now));
        let back: common::InboxDB = from_document(doc).expect("must decode");
        assert_eq!(back.updated_at, now);

        let mut doc = to_document(&inbox).unwrap();
        doc.insert(
            "updated_at",
            Bson::DateTime(mongodb::bson::DateTime::from_system_time(now.into())),
        );
        assert!(
            from_document::<common::InboxDB>(doc).is_err(),
            "a native BSON date is not readable by InboxDB (the original bug)"
        );
    }

    // -----------------------------------------------------------------------
    // Progress counters that BSON cannot hold (REVIEW.md rev. 2, B21)
    // -----------------------------------------------------------------------

    /// POST a progress body to `/api/v1/inbox/{id}/{op}/progress`.
    async fn post_progress(
        store: Arc<MockInboxStore>,
        inbox_id: ObjectId,
        op: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let route = format!("/api/v1/inbox/{{id}}/{op}/progress");
        let app = Router::new()
            .route(&route, route_handler(&route))
            .with_state(create_test_state(store));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/inbox/{}/{op}/progress", inbox_id.to_hex()))
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        (status, response_json(response).await)
    }

    /// A counter above `i64::MAX` is a 400 and writes nothing; it used to
    /// panic the handler (`to_document(..).unwrap()`).
    #[tokio::test]
    async fn test_progress_counter_beyond_i64_is_rejected() {
        for (op, in_progress, _) in OPS {
            let (store, id) = seed_read_only_store(in_progress, Some("job-1"));
            let (status, body) = post_progress(
                store,
                id,
                op,
                json!({ "job_id": "job-1", "phase": "copying", "total_bytes": u64::MAX }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{op}: {body}");
            assert_eq!(body["error"], "validation_error", "{op}");
            assert!(
                body["message"]
                    .as_str()
                    .unwrap()
                    .contains("must not exceed"),
                "{op}: {body}"
            );
        }
    }

    /// A normal progress report is still stored.
    #[tokio::test]
    async fn test_progress_within_range_is_stored() {
        for (op, in_progress, _) in OPS {
            let mut mock_store = MockInboxStore::new();
            let id = ObjectId::new();
            let inbox = InboxBuilder::new()
                .with_id(id)
                .with_status(in_progress)
                .with_current_job_id("job-1".to_string())
                .build();
            mock_store
                .expect_find_one()
                .returning(move |_| Ok(Some(inbox.clone())));
            mock_store
                .expect_update_one()
                .with(predicate::always(), predicate::always())
                .times(1)
                .returning(|_, _| {
                    let mut res = mongodb::results::UpdateResult::default();
                    res.matched_count = 1;
                    Ok(res)
                });
            let (status, body) = post_progress(
                Arc::new(mock_store),
                id,
                op,
                json!({ "job_id": "job-1", "phase": "copying", "total_bytes": i64::MAX as u64 }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{op}: {body}");
            assert_eq!(body["progress"]["total_bytes"], i64::MAX, "{op}: {body}");
        }
    }
}
