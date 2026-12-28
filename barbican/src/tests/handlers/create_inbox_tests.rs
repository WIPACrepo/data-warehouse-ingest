#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::post,
    };
    use mockall::predicate;
    use mongodb::bson::oid::ObjectId;
    use std::sync::Arc;
    use tower::ServiceExt;

    use crate::handlers::create_inbox;
    use crate::test_utils::create_test_state;
    use common::MockInboxStore;
    use common::test_utils::{create_test_inbox, create_test_request};

    #[tokio::test]
    async fn test_create_inbox_success() {
        let mut mock_store = MockInboxStore::new();

        let expected_inbox = create_test_inbox("test-inbox", 100);
        let _inbox_id = expected_inbox.id.unwrap();

        // Expect find_one to check for duplicates (returns None = no duplicate)
        mock_store
            .expect_find_one()
            .with(predicate::always())
            .times(1)
            .returning(move |_| Ok(None));

        mock_store
            .expect_insert_one()
            .with(predicate::always())
            .times(1)
            .returning(move |_| {
                // InsertOneResult is #[non_exhaustive], use default()
                Ok(mongodb::results::InsertOneResult::default())
            });

        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox", post(create_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let request_body = create_test_request("test-inbox", 100);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/inbox")
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&request_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn test_create_inbox_with_minimal_data() {
        let mut mock_store = MockInboxStore::new();

        let _inbox_id = ObjectId::new();

        // Expect find_one to check for duplicates (returns None = no duplicate)
        mock_store
            .expect_find_one()
            .with(predicate::always())
            .times(1)
            .returning(move |_| Ok(None));

        mock_store
            .expect_insert_one()
            .with(predicate::always())
            .times(1)
            .returning(move |_| {
                // InsertOneResult is #[non_exhaustive], use default()
                Ok(mongodb::results::InsertOneResult::default())
            });

        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox", post(create_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let request_body = create_test_request("minimal-inbox", 0);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/inbox")
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&request_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn test_create_inbox_database_error() {
        let mut mock_store = MockInboxStore::new();

        // Expect find_one to check for duplicates (returns None = no duplicate)
        mock_store
            .expect_find_one()
            .with(predicate::always())
            .times(1)
            .returning(move |_| Ok(None));

        // Use Error::custom() since ErrorKind variants are #[non_exhaustive]
        let db_error = mongodb::error::Error::custom("Database connection failed");

        mock_store
            .expect_insert_one()
            .with(predicate::always())
            .times(1)
            .returning(move |_| Err(db_error.clone()));

        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox", post(create_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let request_body = create_test_request("test-inbox", 100);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/inbox")
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&request_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn test_create_inbox_invalid_json() {
        let mock_store = MockInboxStore::new();
        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox", post(create_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/inbox")
                    .header("Content-Type", "application/json")
                    .body(Body::from("invalid json"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_create_inbox_duplicate_warehouse_path() {
        let mut mock_store = MockInboxStore::new();

        let existing_inbox = create_test_inbox("existing-inbox", 100);

        // Expect find_one to return existing inbox (duplicate)
        mock_store
            .expect_find_one()
            .with(predicate::always())
            .times(1)
            .returning(move |_| Ok(Some(existing_inbox.clone())));

        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox", post(create_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        let request_body = create_test_request("test-inbox", 100);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/inbox")
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&request_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_create_inbox_missing_warehouse_path() {
        let mock_store = MockInboxStore::new();
        let store = Arc::new(mock_store);
        let state = create_test_state(store.clone());
        let app = Router::new()
            .route("/api/v1/inbox", post(create_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));

        // Send request with empty warehouse_path
        let request_body = r#"{"name": "test", "size": 100, "warehouse_path": ""}"#;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/inbox")
                    .header("Content-Type", "application/json")
                    .body(Body::from(request_body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    async fn post_create(app: Router, warehouse_path: &str) -> StatusCode {
        let body = serde_json::json!({"name": "t", "size": 1, "warehouse_path": warehouse_path});
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/inbox")
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    /// Paths that could leave the warehouse, or name a directory a
    /// second way, are rejected before touching the store.
    #[tokio::test]
    async fn test_create_inbox_rejects_unsafe_warehouse_path() {
        for bad in ["/", "../etc", "/exp/../../etc", "/exp/./run1"] {
            // No expectations: any store call would panic.
            let state = create_test_state(Arc::new(MockInboxStore::new()));
            let app = Router::new()
                .route("/api/v1/inbox", post(create_inbox))
                .with_state(state)
                .layer(axum::Extension(crate::test_utils::owner_claims()));
            assert_eq!(
                post_create(app, bad).await,
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }
    }

    /// The duplicate check and the stored document both use the
    /// canonical spelling, so `exp//run1/` and `/exp/run1` collide.
    #[tokio::test]
    async fn test_create_inbox_stores_canonical_warehouse_path() {
        let mut mock_store = MockInboxStore::new();
        mock_store
            .expect_find_one()
            .withf(|filter| *filter == common::warehouse::conflict_filter("warehouse", "/exp/run1"))
            .times(1)
            .returning(|_| Ok(None));
        mock_store
            .expect_insert_one()
            .withf(|inbox| inbox.warehouse_path == "/exp/run1")
            .times(1)
            .returning(|_| Ok(mongodb::results::InsertOneResult::default()));
        let state = create_test_state(Arc::new(mock_store));
        let app = Router::new()
            .route("/api/v1/inbox", post(create_inbox))
            .with_state(state)
            .layer(axum::Extension(crate::test_utils::owner_claims()));
        assert_eq!(post_create(app, "exp//run1/").await, StatusCode::ACCEPTED);
    }

    /// POST a create with an optional `destination`.
    async fn post_create_to(app: Router, destination: Option<&str>) -> StatusCode {
        let mut body = serde_json::json!({"name": "t", "size": 1, "warehouse_path": "/exp/run1"});
        if let Some(d) = destination {
            body["destination"] = serde_json::json!(d);
        }
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/inbox")
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    /// A create without a destination gets the default; a named one is
    /// kept; the conflict check is scoped to it; an unknown one is a 400
    /// before the store is touched.
    #[tokio::test]
    async fn test_create_inbox_destination() {
        for (requested, stored) in [(None, "sim"), (Some("raw"), "raw")] {
            let mut mock_store = MockInboxStore::new();
            mock_store
                .expect_find_one()
                .withf(move |f| *f == common::warehouse::conflict_filter(stored, "/exp/run1"))
                .times(1)
                .returning(|_| Ok(None));
            mock_store
                .expect_insert_one()
                .withf(move |inbox| inbox.destination == stored)
                .times(1)
                .returning(|_| Ok(mongodb::results::InsertOneResult::default()));
            let app = app_with_destinations(Arc::new(mock_store));
            assert_eq!(
                post_create_to(app, requested).await,
                StatusCode::ACCEPTED,
                "{requested:?}"
            );
        }
        // No expectations: any store call would panic.
        let app = app_with_destinations(Arc::new(MockInboxStore::new()));
        assert_eq!(
            post_create_to(app, Some("nope")).await,
            StatusCode::BAD_REQUEST
        );
    }

    fn app_with_destinations(store: Arc<MockInboxStore>) -> Router {
        let mut state = (*create_test_state(store)).clone();
        state.config.destinations = vec!["sim".into(), "raw".into()];
        state.config.default_destination = "sim".into();
        Router::new()
            .route("/api/v1/inbox", post(create_inbox))
            .with_state(Arc::new(state))
            .layer(axum::Extension(crate::test_utils::owner_claims()))
    }
}
