//! Barbican API client for state coordination
//!
//! Calls Barbican's action-based endpoints to transition inbox state.
//! Each method corresponds to a specific `{operation}/{action}` endpoint.

use crate::config::CitadelConfig;
use crate::error::{AppError, Result};
// Request bodies are the shared wire types in `common::api` (D-B1.5), so
// Citadel sends exactly what Barbican's handlers decode.
use common::api::{
    CreateCompleteRequest, CreateFailureRequest, DeleteCompleteRequest, DeleteFailureRequest,
    DeleteProgressRequest, PublishCompleteRequest, PublishFailureRequest, StartRequest,
    TransferProgressRequest,
};
use common::models::InboxDB;
use mongodb::bson::oid::ObjectId;
use std::sync::Arc;
use tracing::{error, info, warn};

/// Trait abstracting the Barbican state-coordination endpoints.
///
/// Extracted from [`BarbicanClient`] so callers (notably the job callback
/// handler and the status poller) can be unit-tested against a mock without a
/// live HTTP client. All methods mirror the corresponding
/// `POST /api/v1/inbox/{id}/{operation}/{action}` Barbican endpoints and
/// return the updated `InboxDB`.
#[async_trait::async_trait]
#[cfg_attr(test, mockall::automock)]
// The progress-reporting methods take one arg per metric the endpoint needs.
#[allow(clippy::too_many_arguments)]
pub trait InboxTransitioner: Send + Sync {
    /// `create/start` — Active -> Creating
    async fn create_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB>;
    /// `create/progress`
    async fn create_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        transferred_bytes: u64,
    ) -> Result<InboxDB>;
    /// `create/complete` — Creating -> Ready
    async fn create_complete(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        inbox_path: &str,
    ) -> Result<InboxDB>;
    /// `create/failure` — Creating -> Failed
    async fn create_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB>;
    /// `publish/start` — Ready -> Publishing
    async fn publish_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB>;
    /// `publish/progress`
    async fn publish_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        total_files: u64,
        processed_files: u64,
        total_bytes: u64,
        transferred_bytes: u64,
    ) -> Result<InboxDB>;
    /// `publish/complete` — Publishing -> Published
    async fn publish_complete(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        files_transferred: u64,
        total_bytes: u64,
        protected_path: &str,
    ) -> Result<InboxDB>;
    /// `publish/failure` — Publishing -> Failed
    async fn publish_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB>;
    /// `delete/start` — Ready/Failed -> Deleting
    async fn delete_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB>;
    /// `delete/progress`
    async fn delete_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        total_bytes: u64,
        deleted_bytes: u64,
    ) -> Result<InboxDB>;
    /// `delete/complete` — Deleting -> Deleted
    async fn delete_complete(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB>;
    /// `delete/failure` — Deleting -> Failed
    async fn delete_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB>;
}

/// Barbican API client
pub struct BarbicanClient {
    config: CitadelConfig,
    client: reqwest::Client,
    /// Optional metrics handle (set via [`BarbicanClient::with_metrics`]).
    metrics: Option<Arc<crate::metrics::CitadelMetrics>>,
    /// Circuit-breaker state (P4.4): `0 = closed`, `1 = open`. After the
    /// cooldown an open breaker is half-open: a single test call is let
    /// through (`probe_in_flight`), the rest still fail fast.
    breaker_open: std::sync::atomic::AtomicU8,
    /// A half-open test call is running.
    probe_in_flight: std::sync::atomic::AtomicBool,
    /// Consecutive `post_action` failures while closed.
    breaker_failures: std::sync::atomic::AtomicU32,
    /// When the breaker was tripped (used to auto half-open).
    ///
    /// A `std::sync::Mutex`, not tokio's: the critical sections are tiny and
    /// never `.await`, and these helpers are called from async code, where
    /// `tokio::sync::Mutex::blocking_lock` panics.
    breaker_opened_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// Source of the Bearer token Barbican's internal routes require (set via
    /// [`BarbicanClient::with_token_provider`]). `None` sends no
    /// `Authorization` header (local/mock setups only).
    token_provider: Option<Arc<common::ServiceTokenProvider>>,
}

/// Whether a call may go to Barbican (circuit breaker).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// Breaker closed.
    Closed,
    /// Breaker half-open: this call is the single test call.
    Probe,
    /// Breaker open: fail fast.
    Rejected,
}

/// Releases the half-open test-call slot when the call ends, however it
/// ends (also if the caller's future is dropped), so a lost test call can
/// never keep the breaker open for good. The outcome itself is recorded by
/// `record_success` / `record_rejection` / `record_failure`.
struct ProbeGuard<'a>(&'a BarbicanClient);

impl Drop for ProbeGuard<'_> {
    fn drop(&mut self) {
        self.0
            .probe_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl<T: InboxTransitioner + Send + Sync> InboxTransitioner for Arc<T> {
    async fn create_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        (**self).create_start(inbox_id, job_id).await
    }
    async fn create_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        transferred_bytes: u64,
    ) -> Result<InboxDB> {
        (**self)
            .create_progress(inbox_id, job_id, phase, transferred_bytes)
            .await
    }
    async fn create_complete(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        inbox_path: &str,
    ) -> Result<InboxDB> {
        (**self).create_complete(inbox_id, job_id, inbox_path).await
    }
    async fn create_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        (**self)
            .create_failure(inbox_id, job_id, error_code, error_message)
            .await
    }
    async fn publish_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        (**self).publish_start(inbox_id, job_id).await
    }
    async fn publish_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        total_files: u64,
        processed_files: u64,
        total_bytes: u64,
        transferred_bytes: u64,
    ) -> Result<InboxDB> {
        (**self)
            .publish_progress(
                inbox_id,
                job_id,
                phase,
                total_files,
                processed_files,
                total_bytes,
                transferred_bytes,
            )
            .await
    }
    async fn publish_complete(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        files_transferred: u64,
        total_bytes: u64,
        protected_path: &str,
    ) -> Result<InboxDB> {
        (**self)
            .publish_complete(
                inbox_id,
                job_id,
                files_transferred,
                total_bytes,
                protected_path,
            )
            .await
    }
    async fn publish_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        (**self)
            .publish_failure(inbox_id, job_id, error_code, error_message)
            .await
    }
    async fn delete_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        (**self).delete_start(inbox_id, job_id).await
    }
    async fn delete_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        total_bytes: u64,
        deleted_bytes: u64,
    ) -> Result<InboxDB> {
        (**self)
            .delete_progress(inbox_id, job_id, phase, total_bytes, deleted_bytes)
            .await
    }
    async fn delete_complete(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        (**self).delete_complete(inbox_id, job_id).await
    }
    async fn delete_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        (**self)
            .delete_failure(inbox_id, job_id, error_code, error_message)
            .await
    }
}

// ---------------------------------------------------------------------------
// InboxTransitioner impl for BarbicanClient
// ---------------------------------------------------------------------------

#[async_trait::async_trait]
impl InboxTransitioner for BarbicanClient {
    async fn create_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        self.create_start(inbox_id, job_id).await
    }
    async fn create_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        transferred_bytes: u64,
    ) -> Result<InboxDB> {
        self.create_progress(inbox_id, job_id, phase, transferred_bytes)
            .await
    }
    async fn create_complete(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        inbox_path: &str,
    ) -> Result<InboxDB> {
        self.create_complete(inbox_id, job_id, inbox_path).await
    }
    async fn create_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        self.create_failure(inbox_id, job_id, error_code, error_message)
            .await
    }
    async fn publish_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        self.publish_start(inbox_id, job_id).await
    }
    async fn publish_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        total_files: u64,
        processed_files: u64,
        total_bytes: u64,
        transferred_bytes: u64,
    ) -> Result<InboxDB> {
        self.publish_progress(
            inbox_id,
            job_id,
            phase,
            total_files,
            processed_files,
            total_bytes,
            transferred_bytes,
        )
        .await
    }
    async fn publish_complete(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        files_transferred: u64,
        total_bytes: u64,
        protected_path: &str,
    ) -> Result<InboxDB> {
        self.publish_complete(
            inbox_id,
            job_id,
            files_transferred,
            total_bytes,
            protected_path,
        )
        .await
    }
    async fn publish_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        self.publish_failure(inbox_id, job_id, error_code, error_message)
            .await
    }
    async fn delete_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        self.delete_start(inbox_id, job_id).await
    }
    async fn delete_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        total_bytes: u64,
        deleted_bytes: u64,
    ) -> Result<InboxDB> {
        self.delete_progress(inbox_id, job_id, phase, total_bytes, deleted_bytes)
            .await
    }
    async fn delete_complete(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        self.delete_complete(inbox_id, job_id).await
    }
    async fn delete_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        self.delete_failure(inbox_id, job_id, error_code, error_message)
            .await
    }
}

// ---------------------------------------------------------------------------
// Error classification
// ---------------------------------------------------------------------------

/// How `post_action` must treat a failed POST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PostErrorKind {
    /// May succeed if sent again (transport, timeout, 429, 5xx). Retried;
    /// counts toward the breaker once retries are exhausted.
    Retryable,
    /// Barbican answered and said no (4xx). Never retried, never counted
    /// toward the breaker: a stale progress report or a double-clicked publish
    /// says nothing about Barbican's health.
    Rejected,
    /// Barbican answered 2xx with a body we cannot parse. Not retried (the
    /// action may have committed), but counted toward the breaker.
    Broken,
}

/// A classified `do_post` failure.
#[derive(Debug)]
pub(crate) struct PostError {
    pub(crate) error: AppError,
    pub(crate) kind: PostErrorKind,
}

impl PostError {
    fn retryable(error: AppError) -> Self {
        Self {
            error,
            kind: PostErrorKind::Retryable,
        }
    }
}

/// Map a non-2xx Barbican status to a typed error and a retry class.
///
/// Typed errors let Citadel's handlers pass 404/409/422 through to their own
/// caller (D-B1.2) instead of turning every refusal into a 502.
pub(crate) fn classify_status(status: reqwest::StatusCode, detail: String) -> PostError {
    use reqwest::StatusCode as S;
    let rejected = |error| PostError {
        error,
        kind: PostErrorKind::Rejected,
    };
    match status {
        S::NOT_FOUND => rejected(AppError::InboxNotFound(detail)),
        S::CONFLICT => rejected(AppError::Conflict(detail)),
        S::UNPROCESSABLE_ENTITY => rejected(AppError::InvalidStateTransition(detail)),
        S::UNAUTHORIZED => rejected(AppError::BadGateway(
            "Barbican rejected Citadel's service token (401); check \
             CITADEL_BARBICAN_CLIENT_ID/SECRET and the Keycloak audience mapper"
                .to_string(),
        )),
        S::FORBIDDEN => rejected(AppError::BadGateway(
            "Barbican refused Citadel's service token (403); grant the \
             Barbican client role 'citadel' to Citadel's service account"
                .to_string(),
        )),
        S::TOO_MANY_REQUESTS => PostError::retryable(AppError::BadGateway(format!(
            "Barbican returned 429: {detail}"
        ))),
        s if s.is_server_error() => PostError::retryable(AppError::BadGateway(format!(
            "Barbican returned {s}: {detail}"
        ))),
        // 400 and any other status: our bug or a misconfiguration.
        s => rejected(AppError::BadGateway(format!(
            "Barbican returned {s}: {detail}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// BarbicanClient
// ---------------------------------------------------------------------------

impl BarbicanClient {
    pub fn new(config: CitadelConfig) -> Self {
        Self {
            client: reqwest::Client::builder()
                // Never follow redirects: the configured URL is the only target
                // (a redirect could downgrade to http or leave the trusted host).
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(
                    config.barbican_api_timeout_secs,
                ))
                .build()
                .expect("HTTP client (TLS backend) must initialize"),
            config,
            metrics: None,
            breaker_open: std::sync::atomic::AtomicU8::new(0),
            probe_in_flight: std::sync::atomic::AtomicBool::new(false),
            breaker_failures: std::sync::atomic::AtomicU32::new(0),
            breaker_opened_at: std::sync::Mutex::new(None),
            token_provider: None,
        }
    }

    /// Attach the service-token provider used to authenticate to Barbican
    /// (`CITADEL_BARBICAN_CLIENT_ID` / `CITADEL_BARBICAN_CLIENT_SECRET`).
    pub fn with_token_provider(mut self, provider: Arc<common::ServiceTokenProvider>) -> Self {
        self.token_provider = Some(provider);
        self
    }

    /// Attach a metrics handle so the client can meter Barbican API errors and
    /// the circuit-breaker gauge.
    pub fn with_metrics(mut self, metrics: Arc<crate::metrics::CitadelMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// How long the breaker stays open before auto half-opening (seconds).
    const HALF_OPEN_AFTER_SECS: u64 = 30;

    /// Lock the trip timestamp, recovering from poisoning (the value is a
    /// plain `Option<Instant>`, so a panicked holder cannot leave it invalid).
    fn lock_opened_at(&self) -> std::sync::MutexGuard<'_, Option<std::time::Instant>> {
        self.breaker_opened_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// May a call go to Barbican now?
    ///
    /// - closed → yes;
    /// - open, within the cooldown → no;
    /// - open, cooldown over (half-open) → yes for **one** caller, the test
    ///   call; everyone else still fails fast until it resolves. It used to
    ///   let every caller through at once.
    fn admit(&self) -> Admission {
        use std::sync::atomic::Ordering::SeqCst;
        if self.breaker_open.load(SeqCst) == 0 {
            return Admission::Closed;
        }
        let cooled_down = self
            .lock_opened_at()
            .is_none_or(|at| at.elapsed().as_secs() >= Self::HALF_OPEN_AFTER_SECS);
        if cooled_down
            && self
                .probe_in_flight
                .compare_exchange(false, true, SeqCst, SeqCst)
                .is_ok()
        {
            return Admission::Probe;
        }
        Admission::Rejected
    }

    /// True when a call now would fail fast.
    #[cfg(test)]
    fn is_breaker_open(&self) -> bool {
        matches!(self.admit(), Admission::Rejected)
    }

    fn trip_breaker(&self) {
        self.breaker_open
            .store(1, std::sync::atomic::Ordering::SeqCst);
        *self.lock_opened_at() = Some(std::time::Instant::now());
        if let Some(m) = self.metrics.as_ref() {
            m.circuit_breaker_state.set(1);
        }
        warn!("Barbican circuit breaker opened");
    }

    fn close_breaker(&self) {
        self.breaker_failures
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.probe_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.breaker_open
            .store(0, std::sync::atomic::Ordering::SeqCst);
        *self.lock_opened_at() = None;
        if let Some(m) = self.metrics.as_ref() {
            m.circuit_breaker_state.set(0);
        }
    }

    /// Record a *retryable* failure that exhausted its retries: meter it and
    /// count it toward the circuit breaker. Definite rejections (4xx) never
    /// reach this; see [`PostError`].
    fn record_failure(&self, label: &str, err: &AppError) {
        if let Some(m) = self.metrics.as_ref() {
            m.barbican_api_errors_total.inc();
        }
        if self.breaker_open.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            // The half-open test call failed: open again, new cooldown.
            self.trip_breaker();
        } else {
            let failures = self
                .breaker_failures
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            // Its own threshold, no longer `barbican_api_retry_max`.
            if failures >= self.config.barbican_breaker_threshold.max(1) {
                self.trip_breaker();
            }
        }
        error!("Barbican {} failed: {}", label, err);
    }

    /// Record a definite rejection (Barbican answered with a 4xx): meter it
    /// only. It says nothing about Barbican's health, so it must not count
    /// toward the breaker.
    fn record_rejection(&self, label: &str, err: &AppError) {
        if let Some(m) = self.metrics.as_ref() {
            m.barbican_api_errors_total.inc();
        }
        // Barbican answered, so it is up: a half-open test call that gets a
        // 4xx closes the breaker, and a failure streak is broken.
        self.close_breaker();
        warn!("Barbican {} rejected: {}", label, err);
    }

    fn record_success(&self) {
        self.close_breaker();
    }

    // -----------------------------------------------------------------------
    // Helper: POST with retries
    // -----------------------------------------------------------------------

    /// POST a body to a Barbican action endpoint.
    ///
    /// - Retryable errors (transport, timeout, 429, 5xx, token unavailable)
    ///   are retried with exponential backoff up to `barbican_api_retry_max`
    ///   times; if they all fail, the failure counts toward the breaker.
    /// - Definite rejections (404, 409, 422, other 4xx, a persistent 401) and
    ///   an unparsable 2xx body return at once with no retry. Only the
    ///   unparsable 2xx counts toward the breaker.
    /// - While the breaker is open, calls fail fast with `ServiceUnavailable`.
    async fn post_action(
        &self,
        url: &str,
        body: &impl serde::Serialize,
        label: &str,
    ) -> Result<InboxDB> {
        // Fail fast while the breaker is open; after the cooldown one caller
        // is the half-open test call.
        let _probe = match self.admit() {
            Admission::Closed => None,
            Admission::Probe => {
                info!(
                    "Barbican circuit breaker half-open; {} is the test call",
                    label
                );
                Some(ProbeGuard(self))
            }
            Admission::Rejected => {
                warn!("Barbican circuit breaker open; failing fast for {}", label);
                return Err(AppError::ServiceUnavailable(
                    "Barbican circuit breaker open".to_string(),
                ));
            }
        };

        let mut retries = 0;
        let mut backoff_ms = self.config.barbican_api_retry_backoff_ms;

        loop {
            match self.do_post(url, body).await {
                Ok(inbox) => {
                    self.record_success();
                    return Ok(inbox);
                }
                Err(PostError {
                    error,
                    kind: PostErrorKind::Rejected,
                }) => {
                    self.record_rejection(label, &error);
                    return Err(error);
                }
                Err(PostError {
                    error,
                    kind: PostErrorKind::Broken,
                }) => {
                    // Barbican accepted the request but answered garbage: not
                    // worth retrying, but it is a health signal.
                    self.record_failure(label, &error);
                    return Err(error);
                }
                Err(PostError {
                    error,
                    kind: PostErrorKind::Retryable,
                }) => {
                    retries += 1;
                    if retries > self.config.barbican_api_retry_max {
                        self.record_failure(label, &error);
                        return Err(error);
                    }
                    warn!(
                        "Barbican {} retry {} after {}ms: {}",
                        label, retries, backoff_ms, error
                    );
                    tokio::time::sleep(tokio::time::Duration::from_millis(backoff_ms)).await;
                    backoff_ms = (backoff_ms * 2).min(30000);
                }
            }
        }
    }

    /// Send one POST, attaching the service token when configured.
    async fn send_once(
        &self,
        url: &str,
        body: &impl serde::Serialize,
    ) -> std::result::Result<reqwest::Response, PostError> {
        let mut request = self.client.post(url).json(body);
        if let Some(provider) = &self.token_provider {
            let token = provider.bearer().await.map_err(|e| {
                PostError::retryable(AppError::ServiceUnavailable(format!(
                    "Barbican service token unavailable: {e}"
                )))
            })?;
            request = request.bearer_auth(token);
        }
        request.send().await.map_err(|e| {
            PostError::retryable(AppError::BadGateway(format!("Request failed: {}", e)))
        })
    }

    /// POST to Barbican once and classify the outcome.
    ///
    /// A 401 means our cached token was rejected (expired or revoked):
    /// invalidate it and retry once with a fresh token. This inner retry is
    /// not a `post_action` retry and does not count toward the breaker.
    async fn do_post(
        &self,
        url: &str,
        body: &impl serde::Serialize,
    ) -> std::result::Result<InboxDB, PostError> {
        let mut response = self.send_once(url, body).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            && let Some(provider) = &self.token_provider
        {
            warn!("Barbican rejected the service token (401); refreshing and retrying once");
            provider.invalidate().await;
            response = self.send_once(url, body).await?;
        }

        let status = response.status();
        if status.is_success() {
            return response.json().await.map_err(|e| PostError {
                error: AppError::BadGateway(format!("Failed to parse Barbican response: {}", e)),
                kind: PostErrorKind::Broken,
            });
        }

        // Barbican's errors are `common::api::ErrorBody`; fall back to the raw
        // text if the body is something else (e.g. a proxy error page).
        let text = response.text().await.unwrap_or_default();
        let detail = serde_json::from_str::<common::api::ErrorBody>(&text)
            .map(|b| b.message)
            .unwrap_or(text);
        Err(classify_status(status, detail))
    }

    // -----------------------------------------------------------------------
    // CREATE actions
    // -----------------------------------------------------------------------

    /// `POST /api/v1/inbox/{id}/create/start`
    pub async fn create_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/create/start",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &StartRequest {
                job_id: job_id.into(),
            },
            "create_start",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/create/progress`
    pub async fn create_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        transferred_bytes: u64,
    ) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/create/progress",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &TransferProgressRequest {
                job_id: job_id.into(),
                phase: phase.into(),
                total_files: 0,
                processed_files: 0,
                total_bytes: 0,
                transferred_bytes,
            },
            "create_progress",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/create/complete`
    pub async fn create_complete(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        inbox_path: &str,
    ) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/create/complete",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &CreateCompleteRequest {
                job_id: job_id.into(),
                inbox_path: inbox_path.into(),
            },
            "create_complete",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/create/failure`
    pub async fn create_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/create/failure",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &CreateFailureRequest {
                job_id: job_id.into(),
                error_code: error_code.into(),
                error_message: error_message.into(),
                total_bytes: 0,
                transferred_bytes: 0,
            },
            "create_failure",
        )
        .await
    }

    // -----------------------------------------------------------------------
    // PUBLISH actions
    // -----------------------------------------------------------------------

    /// `POST /api/v1/inbox/{id}/publish/start`
    pub async fn publish_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/publish/start",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &StartRequest {
                job_id: job_id.into(),
            },
            "publish_start",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/publish/progress`
    #[allow(clippy::too_many_arguments)]
    pub async fn publish_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        total_files: u64,
        processed_files: u64,
        total_bytes: u64,
        transferred_bytes: u64,
    ) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/publish/progress",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &TransferProgressRequest {
                job_id: job_id.into(),
                phase: phase.into(),
                total_files,
                processed_files,
                total_bytes,
                transferred_bytes,
            },
            "publish_progress",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/publish/complete`
    pub async fn publish_complete(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        files_transferred: u64,
        total_bytes: u64,
        protected_path: &str,
    ) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/publish/complete",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &PublishCompleteRequest {
                job_id: job_id.into(),
                files_transferred,
                total_bytes,
                protected_path: protected_path.into(),
            },
            "publish_complete",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/publish/failure`
    pub async fn publish_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/publish/failure",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &PublishFailureRequest {
                job_id: job_id.into(),
                error_code: error_code.into(),
                error_message: error_message.into(),
                files_transferred: 0,
                total_bytes: 0,
            },
            "publish_failure",
        )
        .await
    }

    // -----------------------------------------------------------------------
    // DELETE actions
    // -----------------------------------------------------------------------

    /// `POST /api/v1/inbox/{id}/delete/start`
    pub async fn delete_start(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/delete/start",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &StartRequest {
                job_id: job_id.into(),
            },
            "delete_start",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/delete/progress`
    pub async fn delete_progress(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        phase: &str,
        total_bytes: u64,
        deleted_bytes: u64,
    ) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/delete/progress",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &DeleteProgressRequest {
                job_id: job_id.into(),
                phase: phase.into(),
                total_files: 0,
                processed_files: 0,
                total_bytes,
                deleted_bytes,
            },
            "delete_progress",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/delete/complete`
    pub async fn delete_complete(&self, inbox_id: &ObjectId, job_id: &str) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/delete/complete",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &DeleteCompleteRequest {
                job_id: job_id.into(),
            },
            "delete_complete",
        )
        .await
    }

    /// `POST /api/v1/inbox/{id}/delete/failure`
    pub async fn delete_failure(
        &self,
        inbox_id: &ObjectId,
        job_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<InboxDB> {
        let url = format!(
            "{}/api/v1/inbox/{}/delete/failure",
            self.config.barbican_api_url, inbox_id
        );
        self.post_action(
            &url,
            &DeleteFailureRequest {
                job_id: job_id.into(),
                error_code: error_code.into(),
                error_message: error_message.into(),
                total_bytes: 0,
                deleted_bytes: 0,
            },
            "delete_failure",
        )
        .await
    }
}

#[cfg(test)]
mod breaker_tests {
    use super::*;

    /// Regression: the breaker helpers run inside async request handlers.
    /// With `tokio::sync::Mutex::blocking_lock` they panicked ("Cannot block
    /// the current thread from within a runtime") on every successful call.
    #[tokio::test]
    async fn test_breaker_helpers_do_not_panic_in_async_context() {
        let client = BarbicanClient::new(CitadelConfig::default());
        assert!(!client.is_breaker_open());
        client.trip_breaker();
        assert!(client.is_breaker_open());
        client.close_breaker();
        assert!(!client.is_breaker_open());
    }

    /// Open the breaker as if it had tripped `secs_ago` seconds ago.
    fn opened(client: &BarbicanClient, secs_ago: u64) {
        client.trip_breaker();
        *client.lock_opened_at() =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(secs_ago));
    }

    /// After the cooldown exactly one caller is admitted as the test
    /// call; it used to be every caller.
    #[test]
    fn test_half_open_admits_a_single_test_call() {
        let client = BarbicanClient::new(CitadelConfig::default());
        opened(&client, 1);
        assert_eq!(client.admit(), Admission::Rejected, "within the cooldown");

        opened(&client, BarbicanClient::HALF_OPEN_AFTER_SECS + 1);
        let admitted: Vec<Admission> = (0..10).map(|_| client.admit()).collect();
        assert_eq!(
            admitted.iter().filter(|a| **a == Admission::Probe).count(),
            1,
            "{admitted:?}"
        );
    }

    /// The test call's outcome: success or a 4xx closes; failure re-opens
    /// with a fresh cooldown.
    #[test]
    fn test_half_open_outcomes() {
        let err = AppError::BadGateway("down".into());
        for (outcome, closed) in [("success", true), ("rejection", true), ("failure", false)] {
            let client = BarbicanClient::new(CitadelConfig::default());
            opened(&client, BarbicanClient::HALF_OPEN_AFTER_SECS + 1);
            assert_eq!(client.admit(), Admission::Probe);
            match outcome {
                "success" => client.record_success(),
                "rejection" => client.record_rejection("t", &err),
                _ => client.record_failure("t", &err),
            }
            client
                .probe_in_flight
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let next = client.admit();
            if closed {
                assert_eq!(next, Admission::Closed, "{outcome}");
            } else {
                assert_eq!(next, Admission::Rejected, "{outcome}: new cooldown");
            }
        }
    }

    /// A test call whose future is dropped releases the slot, so the breaker
    /// cannot stay open for good.
    #[test]
    fn test_dropped_test_call_releases_the_slot() {
        let client = BarbicanClient::new(CitadelConfig::default());
        opened(&client, BarbicanClient::HALF_OPEN_AFTER_SECS + 1);
        assert_eq!(client.admit(), Admission::Probe);
        drop(ProbeGuard(&client));
        assert_eq!(client.admit(), Admission::Probe, "slot released");
    }

    /// End to end: with the cooldown over, 10 concurrent calls send exactly
    /// one request to a still-failing Barbican.
    #[tokio::test]
    async fn test_half_open_sends_one_request() {
        use axum::{Router, http::StatusCode, routing::post};
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/api/v1/inbox/{id}/publish/start",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = Arc::new(BarbicanClient::new(CitadelConfig {
            barbican_api_url: url,
            barbican_api_retry_max: 0,
            ..CitadelConfig::default()
        }));
        opened(&client, BarbicanClient::HALF_OPEN_AFTER_SECS + 1);
        let calls: Vec<_> = (0..10)
            .map(|_| {
                let c = client.clone();
                tokio::spawn(async move { c.publish_start(&ObjectId::new(), "job").await })
            })
            .collect();
        let mut fast_fails = 0;
        for call in calls {
            if matches!(call.await.unwrap(), Err(AppError::ServiceUnavailable(_))) {
                fast_fails += 1;
            }
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(fast_fails, 9);
        assert_eq!(
            client.admit(),
            Admission::Rejected,
            "failed test call re-opened it"
        );
    }
}
