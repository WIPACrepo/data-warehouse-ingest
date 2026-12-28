use reqwest::Client;
use serde::{Serialize, de::DeserializeOwned};

use common::AppError;
// Wire types shared with Citadel (D-B1.5): a shape mismatch is a compile
// error, not a runtime parse failure.
use common::api::{CreateInboxRequest, CreateStartedResponse, ErrorBody, JobStartedResponse};
use std::sync::Arc;
use std::time::Duration;

use common::ServiceTokenProvider;
use tracing::{error, info, warn};

use crate::config::Config;

/// Citadel API client for triggering inbox operations
#[derive(Clone)]
pub struct CitadelClient {
    client: Client,
    config: Config,
    /// Bearer token source for Citadel's role-gated routes
    /// (`BARBICAN_CITADEL_CLIENT_ID`/`_CLIENT_SECRET`, or the dev-only
    /// `BARBICAN_CITADEL_SERVICE_TOKEN_FILE`). `None` sends no header.
    token_provider: Option<Arc<ServiceTokenProvider>>,
}

/// Empty body for publish/delete
#[derive(Debug, Serialize)]
struct EmptyBody {}

/// Connect timeout for calls to Citadel.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

impl CitadelClient {
    /// Create a new Citadel client from configuration.
    ///
    /// The token provider refreshes the service token before it expires (the
    /// old implementation read a token file once at startup, so calls failed
    /// with 401 as soon as that token expired).
    pub fn new(
        config: &Config,
        token_provider: Option<Arc<ServiceTokenProvider>>,
    ) -> Result<Self, CitadelError> {
        let timeout = Duration::from_secs(config.citadel_api_timeout_secs);
        let client = Client::builder()
            // Never follow redirects: the configured URL is the only target
            // (a redirect could downgrade to http or leave the trusted host).
            .redirect(reqwest::redirect::Policy::none())
            // A connect that hangs counts as a connection failure and is
            // retried; bound it so retries stay within the deadline.
            .connect_timeout(CONNECT_TIMEOUT.min(timeout))
            .timeout(timeout)
            .build()
            .map_err(|e| CitadelError::ClientCreation(e.to_string()))?;

        Ok(Self {
            client,
            config: config.clone(),
            token_provider,
        })
    }

    /// Build one request, attaching a current service token when configured.
    async fn build_request(
        &self,
        url: &str,
        body: &impl Serialize,
    ) -> Result<reqwest::RequestBuilder, CitadelError> {
        let mut req = self.client.post(url).json(body);
        if let Some(provider) = &self.token_provider {
            let token = provider.bearer().await.map_err(|e| {
                CitadelError::RequestFailed(format!("Citadel service token unavailable: {e}"))
            })?;
            req = req.bearer_auth(token);
        }
        Ok(req)
    }

    /// Trigger a create operation in Citadel
    ///
    /// Calls `POST /api/v1/inbox/{id}/create` on Citadel.
    pub async fn trigger_create(
        &self,
        inbox_id: &str,
        destination: &str,
        warehouse_path: &str,
    ) -> Result<CreateStartedResponse, CitadelError> {
        let url = format!(
            "{}/api/v1/inbox/{}/create",
            self.config.citadel_api_url, inbox_id
        );
        self.call_with_retry(
            &url,
            &CreateInboxRequest {
                destination: destination.into(),
                warehouse_path: warehouse_path.into(),
            },
            "create",
        )
        .await
    }

    /// Trigger a delete operation in Citadel
    ///
    /// Calls `POST /api/v1/inbox/{id}/delete` on Citadel.
    pub async fn trigger_delete(&self, inbox_id: &str) -> Result<JobStartedResponse, CitadelError> {
        let url = format!(
            "{}/api/v1/inbox/{}/delete",
            self.config.citadel_api_url, inbox_id
        );
        self.call_with_retry(&url, &EmptyBody {}, "delete").await
    }

    /// Trigger a publish operation in Citadel
    ///
    /// Calls `POST /api/v1/inbox/{id}/publish` on Citadel.
    pub async fn trigger_publish(
        &self,
        inbox_id: &str,
    ) -> Result<JobStartedResponse, CitadelError> {
        let url = format!(
            "{}/api/v1/inbox/{}/publish",
            self.config.citadel_api_url, inbox_id
        );
        self.call_with_retry(&url, &EmptyBody {}, "publish").await
    }

    /// Generic helper: send a POST to Citadel, retrying only when the
    /// request was certainly **not** delivered.
    ///
    /// - **Connection failure** (connect refused, DNS): Citadel never saw the
    ///   request, so it is retried up to `BARBICAN_CITADEL_API_RETRY_MAX`
    ///   attempts with 1 s, 2 s, 4 s, … backoff.
    /// - **Timeout or any other transport error after sending**: *not*
    ///   retried. A trigger is not idempotent (each POST creates a job), and
    ///   Citadel may already have started the operation, so a retry could
    ///   start a second job. Returned as [`CitadelError::OutcomeUnknown`].
    /// - **401**: the cached service token is invalidated and the request is
    ///   re-sent once with a fresh token (not counted as an attempt).
    /// - **Any other non-2xx**: returned at once as [`CitadelError::ApiError`].
    async fn call_with_retry<T: DeserializeOwned>(
        &self,
        url: &str,
        body: &impl Serialize,
        operation: &str,
    ) -> Result<T, CitadelError> {
        // The whole trigger, retries included, is bounded by
        // `BARBICAN_CITADEL_API_TIMEOUT_SECS`, so it ends before the request
        // carrying it (`BARBICAN_REQUEST_TIMEOUT_SECS`). Citadel may already
        // have started the operation, so running out is "outcome unknown".
        let deadline = Duration::from_secs(self.config.citadel_api_timeout_secs);
        match tokio::time::timeout(deadline, self.attempt_with_retry(url, body, operation)).await {
            Ok(result) => result,
            Err(_) => {
                error!(
                    "{} trigger to Citadel got no answer within {}s; outcome unknown",
                    operation,
                    deadline.as_secs()
                );
                Err(CitadelError::OutcomeUnknown(format!(
                    "no answer from Citadel within {}s",
                    deadline.as_secs()
                )))
            }
        }
    }

    async fn attempt_with_retry<T: DeserializeOwned>(
        &self,
        url: &str,
        body: &impl Serialize,
        operation: &str,
    ) -> Result<T, CitadelError> {
        let mut attempts = 0;
        let mut refreshed_token = false;
        loop {
            attempts += 1;

            let response = self.build_request(url, body).await?.send().await;

            // A 401 means the cached token was rejected (expired/revoked):
            // refresh it and retry once. Not counted as a retry attempt.
            if let Ok(resp) = &response
                && resp.status() == reqwest::StatusCode::UNAUTHORIZED
                && !refreshed_token
                && let Some(provider) = &self.token_provider
            {
                warn!("Citadel rejected the service token (401); refreshing and retrying once");
                provider.invalidate().await;
                refreshed_token = true;
                attempts -= 1;
                continue;
            }

            match response {
                Ok(resp) if resp.status().is_success() => {
                    let result = resp
                        .json::<T>()
                        .await
                        .map_err(|e| CitadelError::ParseResponse(e.to_string()))?;
                    info!("Successfully triggered {} operation", operation);
                    return Ok(result);
                }
                Ok(resp) => {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    // Citadel's errors are `common::api::ErrorBody`; keep the
                    // raw text if the body is something else (proxy page).
                    let detail = serde_json::from_str::<ErrorBody>(&text)
                        .map(|b| b.message)
                        .unwrap_or(text);
                    warn!(
                        "Citadel {} trigger returned {}: {}",
                        operation, status, detail
                    );
                    return Err(CitadelError::ApiError(status, detail));
                }
                Err(e) if e.is_connect() && attempts < self.config.citadel_api_retry_max => {
                    warn!(
                        "Attempt {} to reach Citadel for {} failed, retrying: {}",
                        attempts, operation, e
                    );
                    tokio::time::sleep(Duration::from_millis(1000 * 2u64.pow(attempts - 1))).await;
                }
                Err(e) if e.is_connect() => {
                    error!(
                        "Could not reach Citadel for {} after {} attempts: {}",
                        operation, attempts, e
                    );
                    return Err(CitadelError::RequestFailed(e.to_string()));
                }
                Err(e) => {
                    error!(
                        "{} trigger to Citadel failed after sending; outcome unknown: {}",
                        operation, e
                    );
                    return Err(CitadelError::OutcomeUnknown(e.to_string()));
                }
            }
        }
    }
}

/// Citadel client errors
#[derive(Debug, thiserror::Error)]
pub enum CitadelError {
    #[error("Failed to create HTTP client: {0}")]
    ClientCreation(String),

    /// The request was never delivered (connection failure after all
    /// retries, or no service token). Citadel did nothing.
    #[error("Failed to send request: {0}")]
    RequestFailed(String),

    /// The request may have been delivered (timeout, connection dropped
    /// mid-request): Citadel may or may not have started the operation.
    #[error("Citadel did not answer; the outcome is unknown: {0}")]
    OutcomeUnknown(String),

    #[error("Failed to parse response: {0}")]
    ParseResponse(String),

    /// Citadel answered with a non-2xx status; the string is the error
    /// message from its `ErrorBody` (or the raw body).
    #[error("Citadel API error ({0}): {1}")]
    ApiError(reqwest::StatusCode, String),

    #[error("Configuration error: {0}")]
    ConfigError(String),
}

impl CitadelError {
    /// Map a trigger failure to the error Barbican returns to its own caller
    /// (D-B1.2): Citadel's refusals keep their meaning; infrastructure
    /// problems become 502/503.
    ///
    /// | Citadel result | `AppError` | status |
    /// |---|---|---|
    /// | 404 | `InboxNotFound` | 404 |
    /// | 409 | `Conflict` | 409 |
    /// | 422 | `InvalidStateTransition` | 422 |
    /// | 429 | `TooManyRequests` | 429 |
    /// | 503 | `ServiceUnavailable` | 503 |
    /// | 401/403 | `BadGateway` (service-account misconfiguration) | 502 |
    /// | other status | `BadGateway` | 502 |
    /// | not delivered / outcome unknown / bad body | `BadGateway` | 502 |
    pub fn into_app_error(self) -> AppError {
        use reqwest::StatusCode as S;
        match self {
            CitadelError::ApiError(status, detail) => match status {
                S::NOT_FOUND => AppError::InboxNotFound(detail),
                S::CONFLICT => AppError::Conflict(detail),
                S::UNPROCESSABLE_ENTITY => AppError::InvalidStateTransition(detail),
                S::TOO_MANY_REQUESTS => AppError::TooManyRequests(detail),
                S::SERVICE_UNAVAILABLE => AppError::ServiceUnavailable(detail),
                S::UNAUTHORIZED | S::FORBIDDEN => AppError::BadGateway(format!(
                    "Citadel refused Barbican's service account ({status}); check \
                     BARBICAN_CITADEL_CLIENT_ID/SECRET and its Citadel roles: {detail}"
                )),
                _ => AppError::BadGateway(format!("Citadel returned {status}: {detail}")),
            },
            CitadelError::OutcomeUnknown(e) => AppError::BadGateway(format!(
                "Citadel did not answer; the operation may or may not have started. \
                 Check the inbox status before retrying. ({e})"
            )),
            CitadelError::RequestFailed(e) => {
                AppError::BadGateway(format!("Could not reach Citadel: {e}"))
            }
            CitadelError::ParseResponse(e) => {
                AppError::BadGateway(format!("Unreadable response from Citadel: {e}"))
            }
            CitadelError::ClientCreation(e) | CitadelError::ConfigError(e) => {
                AppError::InternalError(format!("Citadel client error: {e}"))
            }
        }
    }
}
