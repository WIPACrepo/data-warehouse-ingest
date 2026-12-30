//! Synchronous publish/delete trigger (D-B1.2): Barbican returns Citadel's
//! outcome and never writes the inbox itself.
//!
//! Every test seeds a mock store with a `Ready` inbox and **no** `update_one`
//! expectation, so any write by Barbican fails the test.

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::{delete, post},
    };
    use mongodb::bson::oid::ObjectId;
    use serde_json::Value;
    use std::sync::Arc;
    use tower::ServiceExt;

    use crate::handlers::{delete_inbox, publish_inbox};
    use crate::test_utils::citadel_stub::{
        create_test_state_with_citadel, error_body, start_stub_citadel, unreachable_url,
    };
    use crate::test_utils::create_test_state;
    use common::test_utils::create_test_inbox_with_id;
    use common::{InboxStatus, MockInboxStore};

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Publish,
        Delete,
    }

    /// A store holding one `Ready` inbox that may be read but never written.
    fn read_only_store() -> (Arc<MockInboxStore>, ObjectId) {
        let id = ObjectId::new();
        let mut inbox = create_test_inbox_with_id(id, "trigger", 100);
        inbox.status = InboxStatus::Ready;
        let mut store = MockInboxStore::new();
        store
            .expect_find_one()
            .returning(move |_| Ok(Some(inbox.clone())));
        (Arc::new(store), id)
    }

    /// Send the user request for `op` and return status + JSON body.
    async fn call(state: Arc<crate::AppState>, op: Op, id: ObjectId) -> (StatusCode, Value) {
        let (router, method, uri) = match op {
            Op::Publish => (
                Router::new().route("/api/v1/inbox/{id}/publish", post(publish_inbox)),
                "POST",
                format!("/api/v1/inbox/{}/publish", id.to_hex()),
            ),
            Op::Delete => (
                Router::new().route("/api/v1/inbox/{id}", delete(delete_inbox)),
                "DELETE",
                format!("/api/v1/inbox/{}", id.to_hex()),
            ),
        };
        let response = router
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// Citadel's refusals keep their meaning; its infrastructure errors
    /// become 502. Barbican writes nothing in every case.
    #[tokio::test]
    async fn test_citadel_errors_are_mapped() {
        let cases = [
            (
                StatusCode::TOO_MANY_REQUESTS,
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_requests",
            ),
            (StatusCode::CONFLICT, StatusCode::CONFLICT, "conflict"),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_state_transition",
            ),
            (
                StatusCode::NOT_FOUND,
                StatusCode::NOT_FOUND,
                "inbox_not_found",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                StatusCode::BAD_GATEWAY,
                "bad_gateway",
            ),
            (
                StatusCode::FORBIDDEN,
                StatusCode::BAD_GATEWAY,
                "bad_gateway",
            ),
        ];
        for op in [Op::Publish, Op::Delete] {
            for (citadel_status, expected_status, expected_code) in cases {
                let citadel =
                    start_stub_citadel(citadel_status, error_body("x", "from citadel")).await;
                let (store, id) = read_only_store();
                let state = create_test_state_with_citadel(store, &citadel.url);

                let (status, body) = call(state, op, id).await;
                assert_eq!(
                    status, expected_status,
                    "{op:?} / Citadel {citadel_status}: {body}"
                );
                assert_eq!(
                    body["error"], expected_code,
                    "{op:?} / {citadel_status}: {body}"
                );
                assert_eq!(citadel.requests().len(), 1, "{op:?}: exactly one trigger");
            }
        }
    }

    /// Citadel's own message reaches the user for a refusal.
    #[tokio::test]
    async fn test_citadel_message_is_passed_through() {
        let citadel = start_stub_citadel(
            StatusCode::TOO_MANY_REQUESTS,
            error_body(
                "too_many_requests",
                "publish queue is saturated (5 in-flight jobs)",
            ),
        )
        .await;
        let (store, id) = read_only_store();
        let state = create_test_state_with_citadel(store, &citadel.url);
        let (_, body) = call(state, Op::Publish, id).await;
        assert_eq!(
            body["message"],
            "publish queue is saturated (5 in-flight jobs)"
        );
    }

    /// Citadel unreachable: 502, inbox untouched.
    #[tokio::test]
    async fn test_citadel_unreachable_is_bad_gateway() {
        let url = unreachable_url().await;
        for op in [Op::Publish, Op::Delete] {
            let (store, id) = read_only_store();
            let state = create_test_state_with_citadel(store, &url);
            let (status, body) = call(state, op, id).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{op:?}: {body}");
        }
    }

    /// Without a Citadel client nothing would move the inbox: 503.
    #[tokio::test]
    async fn test_no_citadel_client_is_service_unavailable() {
        for op in [Op::Publish, Op::Delete] {
            let (store, id) = read_only_store();
            let (status, body) = call(create_test_state(store), op, id).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{op:?}: {body}");
            assert_eq!(body["error"], "service_unavailable", "{op:?}: {body}");
            let msg = body["message"].as_str().unwrap_or_default();
            // 5xx detail stays in the log; the client gets a reference.
            assert!(
                msg.contains("reference") && !msg.contains("Citadel client"),
                "{op:?}: {msg}"
            );
        }
    }
}
