//! Shared helpers for Citadel's MongoDB integration tests.

#![allow(dead_code)] // each test binary uses a different subset

use std::collections::HashMap;
use std::sync::Mutex;

use mongodb::bson::oid::ObjectId;

use citadel::error::{AppError, Result};
use citadel::integrations::barbican::InboxTransitioner;
use common::auth::ResourceAccess;
use common::{Claims, InboxDB};

/// Records `(method, error_code)` for every call. All calls succeed except
/// `*_start`, which returns `start_error()` when set.
#[derive(Default)]
pub struct RecordingTransitioner {
    pub calls: Mutex<Vec<(String, String)>>,
    pub start_error: Option<fn() -> AppError>,
    /// When set, every non-`*_start` call returns this error.
    pub transition_error: Option<fn() -> AppError>,
}

impl RecordingTransitioner {
    pub fn record(&self, method: &str, code: &str) -> Result<InboxDB> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_string(), code.to_string()));
        if let Some(make_err) = self.start_error
            && method.ends_with("_start")
        {
            return Err(make_err());
        }
        if let Some(make_err) = self.transition_error
            && !method.ends_with("_start")
        {
            return Err(make_err());
        }
        Ok(common::test_utils::create_test_inbox_with_id(
            ObjectId::new(),
            "x",
            0,
        ))
    }
}

#[async_trait::async_trait]
impl InboxTransitioner for RecordingTransitioner {
    async fn create_start(&self, _: &ObjectId, _: &str) -> Result<InboxDB> {
        self.record("create_start", "")
    }
    async fn create_progress(&self, _: &ObjectId, _: &str, _: &str, _: u64) -> Result<InboxDB> {
        self.record("create_progress", "")
    }
    async fn create_complete(&self, _: &ObjectId, _: &str, _: &str) -> Result<InboxDB> {
        self.record("create_complete", "")
    }
    async fn create_failure(&self, _: &ObjectId, _: &str, code: &str, _: &str) -> Result<InboxDB> {
        self.record("create_failure", code)
    }
    async fn publish_start(&self, _: &ObjectId, _: &str) -> Result<InboxDB> {
        self.record("publish_start", "")
    }
    async fn publish_progress(
        &self,
        _: &ObjectId,
        _: &str,
        _: &str,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<InboxDB> {
        self.record("publish_progress", "")
    }
    async fn publish_complete(
        &self,
        _: &ObjectId,
        _: &str,
        _: u64,
        _: u64,
        _: &str,
    ) -> Result<InboxDB> {
        self.record("publish_complete", "")
    }
    async fn publish_failure(&self, _: &ObjectId, _: &str, code: &str, _: &str) -> Result<InboxDB> {
        self.record("publish_failure", code)
    }
    async fn delete_start(&self, _: &ObjectId, _: &str) -> Result<InboxDB> {
        self.record("delete_start", "")
    }
    async fn delete_progress(
        &self,
        _: &ObjectId,
        _: &str,
        _: &str,
        _: u64,
        _: u64,
    ) -> Result<InboxDB> {
        self.record("delete_progress", "")
    }
    async fn delete_complete(&self, _: &ObjectId, _: &str) -> Result<InboxDB> {
        self.record("delete_complete", "")
    }
    async fn delete_failure(&self, _: &ObjectId, _: &str, code: &str, _: &str) -> Result<InboxDB> {
        self.record("delete_failure", code)
    }
}

impl RecordingTransitioner {
    /// The recorded calls so far.
    pub fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

/// Claims holding the given Citadel client roles.
pub fn citadel_claims(roles: &[&str]) -> Claims {
    let mut ra = HashMap::new();
    ra.insert(
        "citadel".to_string(),
        ResourceAccess {
            roles: roles.iter().map(|r| r.to_string()).collect(),
        },
    );
    Claims {
        sub: "tester".into(),
        iss: "iss".into(),
        aud: vec!["citadel".to_string()],
        exp: usize::MAX,
        iat: 0,
        resource_access: Some(ra),
        ..Default::default()
    }
}

/// An `AppState` on `client`/`config` with the given Barbican client and
/// executor (no-op notifiers, a callback secret loaded).
pub fn app_state(
    config: &citadel::config::CitadelConfig,
    client: &mongodb::Client,
    barbican: std::sync::Arc<dyn InboxTransitioner>,
    executor: std::sync::Arc<dyn citadel::jobs::executor::JobExecutor>,
) -> citadel::AppState {
    use std::sync::Arc;
    let auth_cfg =
        common::AuthConfig::from_lookup("CITADEL", common::test_utils::testing_mode_lookup)
            .unwrap();
    citadel::AppState {
        config: Arc::new(config.clone()),
        auth_state: common::build_auth_state(&auth_cfg, "citadel"),
        storage_manager: Arc::new(citadel::storage::manager::StorageManager::new(config)),
        barbican_client: barbican,
        executor,
        catalog_notifier: Arc::new(citadel::integrations::catalog::NoOpCatalogNotifier),
        lta_notifier: Arc::new(citadel::integrations::lta::NoOpLtaNotifier),
        metrics: Arc::new(citadel::metrics::CitadelMetrics::new().unwrap()),
        db_client: Arc::new(client.clone()),
        callback_secret: Arc::new(tokio::sync::RwLock::new(Some("s".into()))),
    }
}

/// A fresh, uniquely named database for one test.
pub async fn fresh_db(prefix: &str) -> (mongodb::Client, citadel::config::CitadelConfig) {
    let config = citadel::config::CitadelConfig {
        mongodb_database: format!("{prefix}_{}", ObjectId::new()),
        ..citadel::config::CitadelConfig::from_env().unwrap_or_default()
    };
    let client = common::db_setup(&config.mongodb_uri, &config.mongodb_database)
        .await
        .expect("Failed to connect to MongoDB");
    (client, config)
}
