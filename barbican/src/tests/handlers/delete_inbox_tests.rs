#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::delete,
    };
    use mockall::predicate;
    use mongodb::bson::{doc, oid::ObjectId};
    use std::sync::Arc;
    use tower::ServiceExt;

    use crate::handlers::delete_inbox;
    use crate::test_utils::create_test_state;
    use common::test_utils::create_test_inbox_with_id;
    use common::{InboxStatus, MockInboxStore};

    #[tokio::test]
    async fn test_delete_inbox_success() {
        let mut mock_store = MockInboxStore::new();

        let inbox_id = ObjectId::new();
        let mut inbox = create_test_inbox_with_id(inbox_id, "test-inbox", 100);
        inbox.status = InboxStatus::Ready;

        mock_store
            .expect_find_one()
            .with(predicate::eq(doc! { "_id": inbox_id }))
            .times(1)
            .returning(move |_| Ok(Some(inbox.clone())));

        // No update_one expectation: Barbican must not write the inbox; Citadel
        // moves it through `delete/start` (D-B1.1).
        let citadel = crate::test_utils::citadel_stub::start_stub_citadel(
            StatusCode::ACCEPTED,
            crate::test_utils::citadel_stub::job_started_body("delete", "job-42"),
        )
        .await;

        let store = Arc::new(mock_store);
        let state = crate::test_utils::citadel_stub::create_test_state_with_citadel(
            store.clone(),
            &citadel.url,
        );
        let app = Router::new()
            .route("/api/v1/inbox/{id}", delete(delete_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/inbox/{}", inbox_id.to_hex()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["job_id"], "job-42", "Citadel's job id is returned");
        assert_eq!(
            citadel.requests(),
            vec![format!("delete {}", inbox_id.to_hex())]
        );
    }

    #[tokio::test]
    async fn test_delete_inbox_not_found() {
        let mut mock_store = MockInboxStore::new();

        let inbox_id = ObjectId::new();

        mock_store
            .expect_find_one()
            .with(predicate::eq(doc! { "_id": inbox_id }))
            .times(1)
            .returning(move |_| Ok(None));

        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox/{id}", delete(delete_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/inbox/{}", inbox_id.to_hex()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_delete_inbox_already_publishing() {
        let mut mock_store = MockInboxStore::new();

        let inbox_id = ObjectId::new();
        let mut inbox = create_test_inbox_with_id(inbox_id, "test-inbox", 100);
        inbox.status = InboxStatus::Publishing;

        mock_store
            .expect_find_one()
            .with(predicate::eq(doc! { "_id": inbox_id }))
            .times(1)
            .returning(move |_| Ok(Some(inbox.clone())));

        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox/{id}", delete(delete_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/inbox/{}", inbox_id.to_hex()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_delete_inbox_already_deleted() {
        let mut mock_store = MockInboxStore::new();

        let inbox_id = ObjectId::new();
        let mut inbox = create_test_inbox_with_id(inbox_id, "deleted-inbox", 100);
        inbox.status = InboxStatus::Deleted;

        mock_store
            .expect_find_one()
            .with(predicate::eq(doc! { "_id": inbox_id }))
            .times(1)
            .returning(move |_| Ok(Some(inbox.clone())));

        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox/{id}", delete(delete_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/inbox/{}", inbox_id.to_hex()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Deleted inbox is not in Ready or Failed state, so returns CONFLICT
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_delete_inbox_database_error() {
        let mut mock_store = MockInboxStore::new();

        let inbox_id = ObjectId::new();
        let db_error = mongodb::error::Error::custom("Database error");

        mock_store
            .expect_find_one()
            .with(predicate::eq(doc! { "_id": inbox_id }))
            .times(1)
            .returning(move |_| Err(db_error.clone()));

        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox/{id}", delete(delete_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/inbox/{}", inbox_id.to_hex()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn test_delete_inbox_invalid_id() {
        let mock_store = MockInboxStore::new();
        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox/{id}", delete(delete_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/inbox/invalid-id")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
