//! Paging rules for `GET /api/v1/inbox` (REVIEW.md rev. 2, B22).

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::get,
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    use crate::handlers::list_inboxes;
    use crate::test_utils::create_test_state;
    use common::MockInboxStore;

    async fn list(store: MockInboxStore, query: &str) -> (StatusCode, serde_json::Value) {
        let app = Router::new()
            .route("/api/v1/inbox", get(list_inboxes))
            .with_state(create_test_state(Arc::new(store)))
            .layer(axum::Extension(crate::test_utils::owner_claims()));
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/inbox?{query}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    /// `limit=0` used to mean "no limit" in MongoDB, bypassing the 1000 cap.
    /// No store call may happen (an unexpected call panics the mock).
    #[tokio::test]
    async fn test_limit_zero_is_rejected() {
        let (status, body) = list(MockInboxStore::new(), "limit=0").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "validation_error");
    }

    /// `offset` beyond MongoDB's signed skip used to overflow `offset + len`.
    #[tokio::test]
    async fn test_huge_offset_is_rejected() {
        let (status, body) = list(MockInboxStore::new(), &format!("offset={}", u64::MAX)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    /// A large limit is clamped to 1000 in the query and the response.
    #[tokio::test]
    async fn test_large_limit_is_clamped() {
        let mut store = MockInboxStore::new();
        store
            .expect_find_many()
            .withf(|_, options| options.limit == Some(1000))
            .times(1)
            .returning(|_, _| Ok(vec![]));
        store.expect_count().returning(|_| Ok(0));
        let (status, body) = list(store, "limit=5000").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["limit"], 1000);
        assert_eq!(body["has_more"], false);
    }
}
