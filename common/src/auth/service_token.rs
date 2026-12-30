//! Service-to-service Bearer tokens (Citadel → Barbican, Barbican → Citadel).
//!
//! A service that calls a peer needs a JWT the peer accepts. The
//! [`ServiceTokenProvider`] obtains one and keeps it fresh:
//!
//! - **Client credentials** (production): Keycloak's
//!   `grant_type=client_credentials` at [`AuthConfig::token_url`], using a
//!   client ID and a client **secret read from an environment variable**
//!   (in Kubernetes, a Secret injected via `env.valueFrom.secretKeyRef`).
//! - **Static file** (development only): a pre-issued token re-read from disk
//!   on every refresh, so an external refresher can rewrite it.
//!
//! The token is cached and refreshed shortly before it expires. After a 401
//! from the peer, callers call [`ServiceTokenProvider::invalidate`] and retry
//! once. See `common/src/docs/auth.md` ("Service-to-service tokens").
//!
//! Variables (for caller prefix `P` and peer `Q`, e.g. `CITADEL`/`BARBICAN`):
//! `{P}_{Q}_CLIENT_ID`, `{P}_{Q}_CLIENT_SECRET`, `{P}_{Q}_SERVICE_TOKEN_FILE`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::auth::claims::whole_seconds;
use crate::auth::config::AuthConfig;
use crate::auth::error::{AuthError, ConfigError};

/// Refresh this long before expiry (capped at half the token lifetime).
const REFRESH_MARGIN: Duration = Duration::from_secs(30);
/// Re-read interval for a static token whose `exp` cannot be read.
const STATIC_FALLBACK_TTL: Duration = Duration::from_secs(60);

/// A secret string that never appears in `Debug`/`Display` output.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Access the secret value. Only call this where it is sent to Keycloak.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl std::fmt::Display for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Where a service token comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceTokenSource {
    /// Keycloak client-credentials grant.
    ClientCredentials {
        token_url: String,
        client_id: String,
        client_secret: SecretString,
    },
    /// Pre-issued token file, re-read on refresh (development only).
    StaticFile(PathBuf),
}

impl ServiceTokenSource {
    /// Load from the process environment; see [`Self::from_lookup`].
    pub fn from_env(
        prefix: &str,
        peer: &str,
        auth: &AuthConfig,
    ) -> Result<Option<Self>, ConfigError> {
        Self::from_lookup(prefix, peer, auth, |name| std::env::var(name).ok())
    }

    /// Parse `{prefix}_{peer}_CLIENT_ID` / `_CLIENT_SECRET` /
    /// `_SERVICE_TOKEN_FILE` (and the global `CI_TESTING` flag).
    ///
    /// - client ID + secret → [`ServiceTokenSource::ClientCredentials`]
    ///   (token URL from `auth`, i.e. the caller's own Keycloak realm);
    /// - token file → [`ServiceTokenSource::StaticFile`];
    /// - nothing → `Ok(None)` (no `Authorization` header is sent), except in
    ///   production, where it is an error.
    ///
    /// Errors: both modes set; an ID without a secret or vice versa; empty
    /// values; static-file mode or nothing configured, unless `CI_TESTING` is set
    /// (testing mode).
    pub fn from_lookup<F>(
        prefix: &str,
        peer: &str,
        auth: &AuthConfig,
        lookup: F,
    ) -> Result<Option<Self>, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let var = |suffix: &str| format!("{prefix}_{peer}_{suffix}");
        let get = |suffix: &str| lookup(&var(suffix)).filter(|v| !v.trim().is_empty());
        // Production unless CI_TESTING is set.
        let production = !crate::config::is_testing_mode(&lookup);

        let client_id = get("CLIENT_ID");
        let client_secret = get("CLIENT_SECRET");
        let token_file = get("SERVICE_TOKEN_FILE");

        let credentials = match (client_id, client_secret) {
            (Some(id), Some(secret)) => Some((id.trim().to_string(), SecretString::new(secret))),
            (None, None) => None,
            (Some(_), None) => {
                return Err(ConfigError::InvalidValue(format!(
                    "{} is set but {} is not",
                    var("CLIENT_ID"),
                    var("CLIENT_SECRET")
                )));
            }
            (None, Some(_)) => {
                return Err(ConfigError::InvalidValue(format!(
                    "{} is set but {} is not",
                    var("CLIENT_SECRET"),
                    var("CLIENT_ID")
                )));
            }
        };

        match (credentials, token_file) {
            (Some(_), Some(_)) => Err(ConfigError::InvalidValue(format!(
                "set either {}/{} or {}, not both",
                var("CLIENT_ID"),
                var("CLIENT_SECRET"),
                var("SERVICE_TOKEN_FILE")
            ))),
            (Some((client_id, client_secret)), None) => Ok(Some(Self::ClientCredentials {
                token_url: auth.token_url(),
                client_id,
                client_secret,
            })),
            (None, Some(_)) if production => Err(ConfigError::InvalidValue(format!(
                "{} (static token) is for development only; use {}/{} (or set CI_TESTING outside production)",
                var("SERVICE_TOKEN_FILE"),
                var("CLIENT_ID"),
                var("CLIENT_SECRET")
            ))),
            (None, Some(path)) => Ok(Some(Self::StaticFile(PathBuf::from(path)))),
            (None, None) if production => Err(ConfigError::InvalidValue(format!(
                "{}/{} must be set (optional only when CI_TESTING is set)",
                var("CLIENT_ID"),
                var("CLIENT_SECRET")
            ))),
            (None, None) => Ok(None),
        }
    }
}

#[derive(Debug)]
struct CachedToken {
    token: String,
    /// When to start refreshing (a margin before expiry).
    refresh_at: Instant,
    /// When the token stops being valid. Between `refresh_at` and this, the
    /// token is still used while one caller refreshes it.
    expires_at: Instant,
}

/// Successful client-credentials response (the fields we use).
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

/// Fetches and caches a service token; cheap to share via `Arc`.
pub struct ServiceTokenProvider {
    source: ServiceTokenSource,
    client: reqwest::Client,
    /// The cached token. Held only to read or replace it, never across a
    /// fetch.
    cache: Mutex<Option<CachedToken>>,
    /// Held across a fetch: one fetch at a time.
    refresh_lock: Mutex<()>,
}

impl std::fmt::Debug for ServiceTokenProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `source` redacts the secret; never print the cached token.
        f.debug_struct("ServiceTokenProvider")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl ServiceTokenProvider {
    pub fn new(source: ServiceTokenSource) -> Self {
        Self {
            source,
            client: reqwest::Client::builder()
                // Never follow redirects: the configured URL is the only target
                // (a redirect could downgrade to http or leave the trusted host).
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .expect("HTTP client (TLS backend) must initialize"),
            cache: Mutex::new(None),
            refresh_lock: Mutex::new(()),
        }
    }

    pub fn source(&self) -> &ServiceTokenSource {
        &self.source
    }

    /// A currently valid Bearer token.
    ///
    /// - Before `refresh_at`: the cached token.
    /// - Between `refresh_at` and expiry: the cached token **immediately**;
    ///   one caller (whoever gets the refresh lock without waiting) fetches a
    ///   new one. If that fetch fails, the still-valid token is returned and
    ///   the next call tries again.
    /// - No token, or expired: callers wait for a single shared fetch.
    ///
    /// The lock used to be held across the HTTP request, so while Keycloak
    /// was slow every call waited, although the cached token was still valid.
    pub async fn bearer(&self) -> Result<String, AuthError> {
        let now = Instant::now();
        let still_valid = {
            let cache = self.cache.lock().await;
            match cache.as_ref() {
                Some(c) if now < c.refresh_at => return Ok(c.token.clone()),
                Some(c) if now < c.expires_at => Some(c.token.clone()),
                _ => None,
            }
        };

        if let Some(valid) = still_valid {
            // Refresh early, without making anyone else wait.
            if let Ok(_refreshing) = self.refresh_lock.try_lock() {
                match self.fetch().await {
                    Ok(fresh) => return Ok(self.store(fresh).await),
                    Err(e) => {
                        warn!("Early service-token refresh failed; using the current token: {e}")
                    }
                }
            }
            return Ok(valid);
        }

        // No usable token: one fetch, shared by everyone waiting here.
        let _refreshing = self.refresh_lock.lock().await;
        {
            let cache = self.cache.lock().await;
            if let Some(c) = cache.as_ref()
                && Instant::now() < c.expires_at
            {
                return Ok(c.token.clone()); // fetched while we waited
            }
        }
        let fresh = self.fetch().await?;
        Ok(self.store(fresh).await)
    }

    async fn store(&self, fresh: CachedToken) -> String {
        let token = fresh.token.clone();
        *self.cache.lock().await = Some(fresh);
        token
    }

    /// Drop the cached token so the next [`Self::bearer`] fetches a new one
    /// (call after the peer answers 401).
    pub async fn invalidate(&self) {
        *self.cache.lock().await = None;
    }

    async fn fetch(&self) -> Result<CachedToken, AuthError> {
        match &self.source {
            ServiceTokenSource::ClientCredentials {
                token_url,
                client_id,
                client_secret,
            } => {
                let response = self
                    .client
                    .post(token_url)
                    .form(&[
                        ("grant_type", "client_credentials"),
                        ("client_id", client_id.as_str()),
                        ("client_secret", client_secret.expose()),
                    ])
                    .send()
                    .await
                    .map_err(|e| {
                        AuthError::TokenRequestFailed(format!("token request failed: {e}"))
                    })?;
                if !response.status().is_success() {
                    // Body may echo request details; log status only.
                    return Err(AuthError::TokenRequestFailed(format!(
                        "token endpoint returned {}",
                        response.status()
                    )));
                }
                let body: TokenResponse = response.json().await.map_err(|e| {
                    AuthError::TokenRequestFailed(format!("invalid token response: {e}"))
                })?;
                info!(client_id = %client_id, expires_in = body.expires_in, "Obtained service token");
                let lifetime = Duration::from_secs(body.expires_in);
                Ok(CachedToken {
                    token: body.access_token,
                    refresh_at: refresh_at(lifetime),
                    expires_at: Instant::now() + lifetime,
                })
            }
            ServiceTokenSource::StaticFile(path) => {
                let token = tokio::fs::read_to_string(path)
                    .await
                    .map_err(|e| {
                        AuthError::TokenRequestFailed(format!(
                            "cannot read service token file {}: {e}",
                            path.display()
                        ))
                    })?
                    .trim()
                    .to_string();
                let (refresh_at, expires_at) = match unverified_expiry(&token) {
                    Some(remaining) => (refresh_at(remaining), Instant::now() + remaining),
                    None => {
                        warn!(
                            "Service token in {} has no readable exp; re-reading every {}s",
                            path.display(),
                            STATIC_FALLBACK_TTL.as_secs()
                        );
                        // Expiry unknown: do not use it past the re-read.
                        let at = Instant::now() + STATIC_FALLBACK_TTL;
                        (at, at)
                    }
                };
                Ok(CachedToken {
                    token,
                    refresh_at,
                    expires_at,
                })
            }
        }
    }
}

/// When to refresh a token valid for `lifetime`: `REFRESH_MARGIN` early, but
/// never earlier than half-way through (short-lived tokens).
fn refresh_at(lifetime: Duration) -> Instant {
    let margin = REFRESH_MARGIN.min(lifetime / 2);
    Instant::now() + lifetime.saturating_sub(margin)
}

/// Remaining lifetime of a JWT from its `exp`, **without** verifying the
/// signature (only used to schedule our own refresh; the peer verifies it).
fn unverified_expiry(token: &str) -> Option<Duration> {
    #[derive(Deserialize)]
    struct Exp {
        #[serde(deserialize_with = "whole_seconds")]
        exp: usize,
    }
    let mut validation = jsonwebtoken::Validation::default();
    validation.insecure_disable_signature_validation();
    validation.validate_exp = false;
    validation.validate_aud = false;
    validation.required_spec_claims.clear();
    let data = jsonwebtoken::decode::<Exp>(
        token,
        &jsonwebtoken::DecodingKey::from_secret(&[]),
        &validation,
    )
    .ok()?;
    let remaining = i64::try_from(data.claims.exp).ok()? - chrono::Utc::now().timestamp();
    Some(Duration::from_secs(remaining.max(0) as u64))
}
