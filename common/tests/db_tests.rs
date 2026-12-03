//! Integration tests requiring a running MongoDB instance
//!
//! Run with: `cargo test --package common --features integration-tests`
//! (`integration-tests` implies `test-utils`, which provides `InboxBuilder`).

#![cfg(feature = "integration-tests")]

use common::{
    adapters::MongoInboxStore,
    db::{db_collection, db_database, db_setup},
    models::InboxDB,
    test_utils::InboxBuilder,
    traits::InboxStore,
};
use mongodb::Collection;

fn env_uri() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "mongodb://localhost:27017".to_string())
}

fn env_db() -> String {
    std::env::var("DATABASE_NAME").unwrap_or_else(|_| "data_warehouse".to_string())
}

#[tokio::test]
async fn test_db_setup_with_default_url() {
    let uri = env_uri();
    let db_name = env_db();
    let result = db_setup(&uri, &db_name).await;
    assert!(result.is_ok());
}

async fn clear_db(client: &mongodb::Client) -> Result<(), mongodb::error::Error> {
    let db_name = env_db();
    let db = db_database(client, &db_name);
    let collection_names = db.list_collection_names().await?;

    for name in collection_names {
        if !name.starts_with("system.") {
            db.collection::<mongodb::bson::Document>(&name)
                .drop()
                .await?;
        }
    }

    Ok(())
}

#[tokio::test]
async fn test_mongo_inbox_store_insert_and_find() {
    let uri = env_uri();
    let db_name = env_db();
    let client = db_setup(&uri, &db_name).await.expect("db_setup failed");
    clear_db(&client).await.expect("clear_db failed");

    let collection: Collection<InboxDB> = db_collection(&client, &db_name, "tests");
    let store = MongoInboxStore::new(collection);

    let inbox = InboxBuilder::new()
        .with_name("Integration Test Inbox")
        .build();

    let result = store.insert_one(inbox.clone()).await;
    assert!(result.is_ok());

    let filter = mongodb::bson::doc! { "name": "Integration Test Inbox" };
    let found = store.find_one(filter).await.unwrap();

    assert!(found.is_some());
    assert_eq!(found.unwrap().name, "Integration Test Inbox");

    clear_db(&client).await.expect("clear_db cleanup failed");
}

/// `warehouse::conflict_filter` against MongoDB: the whole policy table of
/// `common::warehouse` (exact path forever; open inboxes block ancestors
/// and descendants; published ones block only paths above them; deleted
/// ones block nothing but their own path).
#[tokio::test]
async fn test_warehouse_conflict_filter_policy() {
    use common::InboxStatus::{Active, Deleted, Failed, Published};
    use common::warehouse::conflict_filter;

    // Its own database: other tests here clear every collection of the
    // shared one while they run.
    let db_name = format!("conflict_{}", mongodb::bson::oid::ObjectId::new());
    let client = db_setup(&env_uri(), &db_name).await.unwrap();
    let coll: Collection<InboxDB> = db_collection(&client, &db_name, "inboxes");
    for (path, status) in [
        ("/open", Active),
        ("/failed", Failed),
        ("/pub", Published),
        ("/gone", Deleted),
        ("/deep/x/open", Active),
        ("/re.x", Active),
    ] {
        let mut inbox = common::test_utils::create_test_inbox_with_status("t", 0, status);
        inbox.warehouse_path = path.to_string();
        coll.insert_one(&inbox).await.unwrap();
    }
    let blocked = |path: &'static str| {
        let coll = coll.clone();
        async move {
            coll.find_one(conflict_filter("warehouse", path))
                .await
                .unwrap()
                .map(|i| i.warehouse_path)
        }
    };

    // Exact path: taken forever, whatever the status.
    for path in ["/open", "/pub", "/gone", "/failed"] {
        assert_eq!(blocked(path).await.as_deref(), Some(path), "{path}");
    }
    // Below an open (or failed) inbox: refused.
    assert_eq!(blocked("/open/a").await.as_deref(), Some("/open"));
    assert_eq!(blocked("/failed/a/b").await.as_deref(), Some("/failed"));
    // Below a published or deleted inbox: allowed.
    assert_eq!(blocked("/pub/a").await, None);
    assert_eq!(blocked("/gone/a").await, None);
    // Above an open inbox: refused (also several levels up).
    assert_eq!(blocked("/deep").await.as_deref(), Some("/deep/x/open"));
    assert_eq!(blocked("/deep/x").await.as_deref(), Some("/deep/x/open"));
    // Siblings and look-alikes do not conflict; `.` is literal.
    assert_eq!(blocked("/openx").await, None);
    assert_eq!(blocked("/deep/y").await, None);
    assert_eq!(blocked("/reXx/a").await, None);
    assert_eq!(blocked("/re.x/a").await.as_deref(), Some("/re.x"));

    // Another destination never conflicts, even on the same path.
    assert_eq!(
        coll.find_one(conflict_filter("other", "/open"))
            .await
            .unwrap()
            .map(|i| i.warehouse_path),
        None
    );

    // Above a published inbox: refused (could never commit).
    let mut inbox = common::test_utils::create_test_inbox_with_status("t", 0, Published);
    inbox.warehouse_path = "/top/pubchild".to_string();
    coll.insert_one(&inbox).await.unwrap();
    assert_eq!(blocked("/top").await.as_deref(), Some("/top/pubchild"));

    client.database(&db_name).drop().await.ok();
}
