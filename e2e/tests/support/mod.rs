//! Test harness: a mock Keycloak, Barbican and Citadel in one process, each
//! service pointed at the other, sharing one throwaway MongoDB database.
//!
//! - Both services run their real routers (`barbican::create_app`,
//!   `citadel::create_app`) with real JWT validation and real HTTP clients.
//! - Service-to-service tokens come from token files
//!   (`ServiceTokenSource::StaticFile`) signed by the mock Keycloak with the
//!   audience and roles each peer requires.
//! - Citadel uses a [`ScriptedExecutor`]: it records submissions instead of
//!   running `citadel-job`. Tests finish a job by POSTing Citadel's real
//!   `/api/v1/job/callback` with an admin JWT, which is how an operator (or
//!   the job) completes one. This keeps the tests independent of the job
//!   binary and its filesystem layout.
//! - Barbican's background loops are not started; Citadel's status poller is
//!   not started.

#![allow(dead_code)] // Each test binary uses a different subset.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::test_utils::{TestKeycloak, start_test_keycloak};
use mongodb::bson::oid::ObjectId;
use serde_json::{Value, json};

use citadel::error::{AppError, Result as CitadelResult};
use citadel::jobs::executor::JobExecutor;
use citadel::jobs::types::ExecutorJobState;
use citadel::models::JobDB;

const TOKEN_TTL_SECS: i64 = 3600;
/// Username of the user the harness acts as (owner of the inboxes it creates).
pub const E2E_USER: &str = "e2e-user";
/// POSIX uid/gid of [`E2E_USER`].
pub const E2E_USER_ID: u32 = 5000;

/// Executor that records submitted job ids and never runs anything.
#[derive(Default)]
pub struct ScriptedExecutor {
    pub submitted: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl JobExecutor for ScriptedExecutor {
    async fn submit(&self, job: &JobDB, _job_key: &str) -> CitadelResult<String> {
        self.submitted.lock().unwrap().push(job.job_id.clone());
        Ok(format!("scripted-{}", job.job_id))
    }
    async fn cancel(&self, _: &str) -> CitadelResult<()> {
        Ok(())
    }
    async fn status(&self, _: &str) -> CitadelResult<ExecutorJobState> {
        Err(AppError::K8sApiError(
            "scripted executor has no status".into(),
        ))
    }
}

/// Knobs for one harness.
#[derive(Clone, Copy)]
pub struct Options {
    pub publish_queue_limit: usize,
    pub delete_queue_limit: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            publish_queue_limit: 10,
            delete_queue_limit: 10,
        }
    }
}

/// A running Barbican + Citadel pair.
pub struct Harness {
    pub barbican_url: String,
    pub citadel_url: String,
    pub executor: Arc<ScriptedExecutor>,
    pub mongo: mongodb::Client,
    pub db_name: String,
    kc: TestKeycloak,
    http: reqwest::Client,
    _tmp: tempfile::TempDir,
}

impl Harness {
    pub async fn start(opts: Options) -> Self {
        let kc = start_test_keycloak("e2e").await;
        let tmp = tempfile::tempdir().unwrap();
        let db_name = format!("e2e_{}", ObjectId::new());
        let mongo_uri = std::env::var("MONGODB_URI")
            .unwrap_or_else(|_| "mongodb://localhost:27017".to_string());
        let mongo = common::db_setup(&mongo_uri, &db_name)
            .await
            .expect("e2e tests need MongoDB (set MONGODB_URI)");

        // Bind both listeners first: each service needs the other's URL.
        let b_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let barbican_url = format!("http://{}", b_listener.local_addr().unwrap());
        let citadel_url = format!("http://{}", c_listener.local_addr().unwrap());

        // Service tokens, as each peer expects them.
        let to_citadel = tmp.path().join("barbican-to-citadel.jwt");
        std::fs::write(
            &to_citadel,
            kc.token("citadel", "citadel", &["read", "write"], TOKEN_TTL_SECS),
        )
        .unwrap();
        let to_barbican = tmp.path().join("citadel-to-barbican.jwt");
        std::fs::write(
            &to_barbican,
            kc.token(
                "barbican",
                "barbican",
                &[barbican::INTERNAL_ROLE],
                TOKEN_TTL_SECS,
            ),
        )
        .unwrap();

        // --- Barbican ---
        let b_config = barbican::Config {
            mongodb_uri: mongo_uri.clone(),
            mongodb_database: db_name.clone(),
            citadel_api_url: citadel_url.clone(),
            citadel_api_retry_max: 1,
            citadel_api_timeout_secs: 10,
            // `ghost` is known to Barbican only: a name mismatch between
            // the services (tests show what that does).
            destinations: vec!["warehouse".into(), "other".into(), "ghost".into()],
            default_destination: "warehouse".into(),
            ..barbican::Config::default()
        };
        let collection =
            common::db_collection(&mongo, &db_name, &b_config.mongodb_inbox_collection);
        barbican::db::ensure_inbox_indexes(&collection).await;
        let b_state = Arc::new(barbican::AppState::new(
            Arc::new(common::MongoInboxStore::new(collection)),
            b_config,
            common::build_auth_state(&kc.auth_config("barbican"), "barbican"),
            Some(Arc::new(common::ServiceTokenProvider::new(
                common::ServiceTokenSource::StaticFile(to_citadel),
            ))),
        ));
        let b_app = barbican::create_app(b_state);

        // --- Citadel ---
        let c_config = citadel::config::CitadelConfig {
            mongodb_uri: mongo_uri,
            mongodb_database: db_name.clone(),
            inbox_base_path: tmp.path().join("inboxes"),
            destinations: [
                ("warehouse".to_string(), tmp.path().join("protected")),
                ("other".to_string(), tmp.path().join("other")),
            ]
            .into(),
            barbican_api_url: barbican_url.clone(),
            barbican_api_retry_max: 1,
            barbican_api_retry_backoff_ms: 10,
            barbican_api_timeout_secs: 5,
            queue_publish_rate_limit: opts.publish_queue_limit,
            queue_delete_rate_limit: opts.delete_queue_limit,
            // Directories stay the test user's (no chown without privilege).
            inbox_ownership: citadel::config::InboxOwnership::Off,
            ..citadel::config::CitadelConfig::default()
        };
        std::fs::create_dir_all(&c_config.inbox_base_path).unwrap();
        std::fs::create_dir_all(&c_config.destinations["warehouse"]).unwrap();
        let executor = Arc::new(ScriptedExecutor::default());
        let barbican_client =
            citadel::integrations::barbican::BarbicanClient::new(c_config.clone())
                .with_token_provider(Arc::new(common::ServiceTokenProvider::new(
                    common::ServiceTokenSource::StaticFile(to_barbican),
                )));
        let c_state = citadel::AppState {
            config: Arc::new(c_config.clone()),
            auth_state: common::build_auth_state(&kc.auth_config("citadel"), "citadel"),
            storage_manager: Arc::new(citadel::storage::manager::StorageManager::new(&c_config)),
            barbican_client: Arc::new(barbican_client),
            executor: executor.clone(),
            catalog_notifier: Arc::new(citadel::integrations::catalog::NoOpCatalogNotifier),
            lta_notifier: Arc::new(citadel::integrations::lta::NoOpLtaNotifier),
            metrics: Arc::new(citadel::metrics::CitadelMetrics::new().unwrap()),
            db_client: Arc::new(mongo.clone()),
            // Citadel requires a callback secret at startup; mirror that.
            callback_secret: Arc::new(tokio::sync::RwLock::new(Some(
                "e2e-callback-secret".to_string(),
            ))),
        };
        let c_app = citadel::create_app(c_state);

        tokio::spawn(async move { axum_serve(b_listener, b_app).await });
        tokio::spawn(async move { axum_serve(c_listener, c_app).await });

        Self {
            barbican_url,
            citadel_url,
            executor,
            mongo,
            db_name,
            kc,
            http: reqwest::Client::new(),
            _tmp: tmp,
        }
    }

    /// Drop the test database.
    pub async fn cleanup(self) {
        self.mongo.database(&self.db_name).drop().await.ok();
    }

    /// Token of the default test user, who owns the inboxes this harness
    /// creates.
    fn user_token(&self) -> String {
        self.kc.user_token(
            "barbican",
            "barbican",
            &["read", "write"],
            TOKEN_TTL_SECS,
            E2E_USER,
            E2E_USER_ID,
        )
    }

    fn citadel_admin_token(&self) -> String {
        self.kc
            .token("citadel", "citadel", &["admin"], TOKEN_TTL_SECS)
    }

    /// A Barbican token for another person (`roles` on Barbican), with
    /// POSIX ids `id`.
    pub fn token_for(&self, username: &str, id: u32, roles: &[&str]) -> String {
        self.kc
            .user_token("barbican", "barbican", roles, TOKEN_TTL_SECS, username, id)
    }

    /// Send a user request to Barbican as the default user; returns status
    /// and JSON body (`Null` if the body is empty or not JSON).
    pub async fn barbican(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (reqwest::StatusCode, Value) {
        self.barbican_as(&self.user_token(), method, path, body)
            .await
    }

    /// Send a request to Barbican with `token`.
    pub async fn barbican_as(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (reqwest::StatusCode, Value) {
        let mut req = self
            .http
            .request(method, format!("{}{}", self.barbican_url, path))
            .bearer_auth(token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status();
        let json = resp.json::<Value>().await.unwrap_or(Value::Null);
        (status, json)
    }

    /// Create an inbox through Barbican and wait until Citadel has made it
    /// `ready`. Returns its id.
    pub async fn create_ready_inbox(&self, name: &str) -> String {
        let (status, body) = self
            .barbican(
                reqwest::Method::POST,
                "/api/v1/inbox",
                Some(json!({
                    "name": name,
                    "size": 100,
                    "warehouse_path": format!("/warehouse/{name}/{}", ObjectId::new()),
                })),
            )
            .await;
        assert_eq!(status, reqwest::StatusCode::ACCEPTED, "create: {body}");
        let id = body["inbox_id"].as_str().unwrap().to_string();
        self.wait_for_status(&id, "ready").await;
        id
    }

    /// Fetch an inbox from Barbican.
    pub async fn inbox(&self, id: &str) -> Value {
        let (status, body) = self
            .barbican(reqwest::Method::GET, &format!("/api/v1/inbox/{id}"), None)
            .await;
        assert_eq!(status, reqwest::StatusCode::OK, "get inbox: {body}");
        body
    }

    /// Poll Barbican until the inbox reaches `status` (10 s limit).
    pub async fn wait_for_status(&self, id: &str, status: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let inbox = self.inbox(id).await;
            if inbox["status"] == status {
                return inbox;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "inbox {id} never reached {status}; last: {inbox}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Finish a job through Citadel's real callback route, as an operator
    /// with the Citadel `admin` role.
    pub async fn complete_job(&self, job_id: &str, success: bool) {
        let resp = self
            .http
            .post(format!("{}/api/v1/job/callback", self.citadel_url))
            .bearer_auth(self.citadel_admin_token())
            .json(&json!({
                "job_id": job_id,
                "status": if success { "completed" } else { "failed" },
                "result": {
                    "success": success,
                    "files_transferred": 1,
                    "total_bytes": 100,
                },
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        assert!(
            status.is_success(),
            "callback for {job_id}: {status} {}",
            resp.text().await.unwrap_or_default()
        );
    }

    /// Number of job documents Citadel holds for an inbox.
    pub async fn job_count(&self, inbox_id: &str) -> u64 {
        let config = citadel::config::CitadelConfig {
            mongodb_database: self.db_name.clone(),
            ..citadel::config::CitadelConfig::default()
        };
        citadel::db::jobs_collection(&self.mongo, &config)
            .count_documents(mongodb::bson::doc! {
                "inbox_id": ObjectId::parse_str(inbox_id).unwrap()
            })
            .await
            .unwrap()
    }
}

async fn axum_serve(listener: tokio::net::TcpListener, app: axum::Router) {
    axum::serve(listener, app).await.unwrap();
}
