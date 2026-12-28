//! Inbox ownership (DESIGN_GOALS F11): the owner comes from the token, and
//! only the owner and `admin` may see or act on an inbox; everyone else gets
//! `404`, as for a missing inbox.

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::{get, post},
    };
    use mongodb::bson::oid::ObjectId;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    use crate::handlers::list_inboxes::owner_filter;
    use crate::handlers::{create_inbox, delete_inbox, get_inbox, list_inboxes, publish_inbox};
    use crate::test_utils::{
        TEST_OWNER_ID, TEST_OWNER_USERNAME, admin_claims, create_test_state, other_user_claims,
        owner_claims, user_claims,
    };
    use common::test_utils::InboxBuilder;
    use common::{Claims, InboxDB, InboxStatus, MockInboxStore};

    /// The external routes, with `claims` as the authenticated caller.
    fn app(store: MockInboxStore, claims: Claims) -> Router {
        Router::new()
            .route("/api/v1/inbox", post(create_inbox).get(list_inboxes))
            .route("/api/v1/inbox/{id}", get(get_inbox).delete(delete_inbox))
            .route("/api/v1/inbox/{id}/publish", post(publish_inbox))
            .with_state(create_test_state(Arc::new(store)))
            .layer(axum::Extension(claims))
    }

    async fn send(
        app: Router,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(b) => {
                req = req.header("Content-Type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let response = app.oneshot(req.body(body).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// A store holding one `ready` inbox owned by the default test owner.
    fn store_with_inbox(id: ObjectId) -> MockInboxStore {
        let inbox = InboxBuilder::new()
            .with_id(id)
            .with_status(InboxStatus::Ready)
            .build();
        let mut store = MockInboxStore::new();
        store
            .expect_find_one()
            .returning(move |_| Ok(Some(inbox.clone())));
        store
    }

    #[tokio::test]
    async fn get_is_owner_or_admin_only() {
        let id = ObjectId::new();
        let uri = format!("/api/v1/inbox/{}", id.to_hex());

        let (status, body) =
            send(app(store_with_inbox(id), owner_claims()), "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["owner"]["username"], TEST_OWNER_USERNAME);
        assert_eq!(body["owner"]["uid"], TEST_OWNER_ID);

        let (status, body) = send(
            app(store_with_inbox(id), other_user_claims()),
            "GET",
            &uri,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "inbox_not_found");

        let (status, _) = send(app(store_with_inbox(id), admin_claims()), "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Another user's publish/delete is a 404 before any state check or
    /// Citadel call.
    #[tokio::test]
    async fn publish_and_delete_by_another_user_are_not_found() {
        let id = ObjectId::new();
        for (method, uri) in [
            ("POST", format!("/api/v1/inbox/{}/publish", id.to_hex())),
            ("DELETE", format!("/api/v1/inbox/{}", id.to_hex())),
        ] {
            let (status, body) = send(
                app(store_with_inbox(id), other_user_claims()),
                method,
                &uri,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
            assert_eq!(body["error"], "inbox_not_found");

            // Owner and admin pass the check; with no Citadel client in the
            // test state the trigger then answers 503.
            for claims in [owner_claims(), admin_claims()] {
                let (status, _) = send(app(store_with_inbox(id), claims), method, &uri, None).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}");
            }
        }
    }

    /// The owner is the caller (username + POSIX ids from the token); an
    /// `owner` in the request body is ignored.
    #[tokio::test]
    async fn create_takes_the_owner_from_the_token() {
        let inserted: Arc<Mutex<Option<InboxDB>>> = Arc::default();
        let mut store = MockInboxStore::new();
        store.expect_find_one().returning(|_| Ok(None));
        let sink = inserted.clone();
        store.expect_insert_one().times(1).returning(move |inbox| {
            *sink.lock().unwrap() = Some(inbox);
            Ok(mongodb::results::InsertOneResult::default())
        });

        let body = serde_json::json!({
            "name": "n", "size": 1, "warehouse_path": "/exp/run1",
            "owner": {"username": "mallory", "uid": 0, "gid": 0},
        });
        let (status, _) = send(
            app(store, user_claims("alice", 5123, &["write"])),
            "POST",
            "/api/v1/inbox",
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let owner = inserted.lock().unwrap().take().unwrap().owner;
        assert_eq!(
            owner,
            common::InboxOwner {
                username: "alice".into(),
                uid: 5123,
                gid: 5123
            }
        );
    }

    /// A token without a username or POSIX ids cannot create an inbox, and
    /// nothing is written.
    #[tokio::test]
    async fn create_without_identity_is_forbidden() {
        let mut no_username = owner_claims();
        no_username.preferred_username = None;
        let mut no_uid = owner_claims();
        no_uid.extra.remove("uidNumber");
        let mut root = owner_claims();
        root.extra.insert("uidNumber".into(), serde_json::json!(0));

        for claims in [no_username, no_uid, root] {
            // No expectations: any store call would panic.
            let body = serde_json::json!({"name": "n", "size": 1, "warehouse_path": "/exp/run1"});
            let (status, body) = send(
                app(MockInboxStore::new(), claims),
                "POST",
                "/api/v1/inbox",
                Some(body),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "forbidden");
        }
    }

    #[test]
    fn owner_filter_rules() {
        // Admin: everything, or the requested owner.
        assert_eq!(owner_filter(true, Some("adm"), None).unwrap(), None);
        assert_eq!(
            owner_filter(true, None, Some("bob")).unwrap(),
            Some("bob".into())
        );
        // Others: always their own; asking for another owner is 403.
        assert_eq!(
            owner_filter(false, Some("alice"), None).unwrap(),
            Some("alice".into())
        );
        assert!(owner_filter(false, Some("alice"), Some("alice")).is_err());
        assert!(owner_filter(false, None, None).is_err());
    }

    /// The owner filter reaches both the query and the count.
    #[tokio::test]
    async fn list_filters_by_owner() {
        async fn filter_for(
            claims: Claims,
            query: &str,
        ) -> (StatusCode, Option<mongodb::bson::Document>) {
            let seen: Arc<Mutex<Option<mongodb::bson::Document>>> = Arc::default();
            let mut store = MockInboxStore::new();
            let sink = seen.clone();
            store.expect_find_many().returning(move |filter, _| {
                *sink.lock().unwrap() = Some(filter);
                Ok(vec![])
            });
            let sink = seen.clone();
            store.expect_count().returning(move |filter| {
                assert_eq!(
                    sink.lock().unwrap().as_ref(),
                    Some(&filter),
                    "count uses the same filter"
                );
                Ok(0)
            });
            let (status, _) = send(
                app(store, claims),
                "GET",
                &format!("/api/v1/inbox{query}"),
                None,
            )
            .await;
            let filter = seen.lock().unwrap().take();
            (status, filter)
        }

        let (status, filter) = filter_for(owner_claims(), "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            filter.unwrap().get_str("owner.username").unwrap(),
            TEST_OWNER_USERNAME
        );

        let (status, filter) = filter_for(admin_claims(), "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!filter.unwrap().contains_key("owner.username"));

        let (status, filter) = filter_for(admin_claims(), "?owner=bob").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(filter.unwrap().get_str("owner.username").unwrap(), "bob");

        let (status, filter) = filter_for(owner_claims(), "?owner=bob").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(filter.is_none(), "no query for a rejected request");
    }
}
