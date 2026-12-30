//! JWKS caching: refresh on unknown `kid`, single-flight fetches, timeouts,
//! failure backoff and bounded use of stale keys.

use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};

use crate::auth::error::AuthError;

/// Custom JWKS structure that we can deserialize
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Jwks {
    pub keys: Vec<Jwk>,
}

/// Custom JWK structure supporting multiple key types
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Jwk {
    pub kty: String,
    pub kid: Option<String>,
    #[serde(rename = "use")]
    pub use_: Option<String>,
    pub alg: Option<String>,
    pub n: Option<String>,
    pub e: Option<String>,
    pub x: Option<String>,
    pub y: Option<String>,
    pub crv: Option<String>,
    #[serde(rename = "x5c")]
    pub x509_chain: Option<Vec<String>>,
}

/// How long a fetch of the JWKS may take in total (connect included).
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long connecting to the JWKS endpoint may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default for how long the last good key set may be used while the JWKS
/// endpoint is unreachable (`{P}_JWKS_MAX_STALE_SECS`).
pub const DEFAULT_MAX_STALE_SECS: u64 = 86_400;
/// Minimum time between refreshes forced by an unknown `kid`, so tokens with
/// made-up key ids can cause at most one fetch per interval.
pub const UNKNOWN_KID_REFRESH_INTERVAL_SECS: i64 = 10;
/// Upper bound of the backoff after failed fetches.
const MAX_BACKOFF_SECS: i64 = 60;

/// What the cache knows.
#[derive(Default)]
struct CacheState {
    /// Last successfully fetched key set and when it was fetched.
    jwks: Option<(Jwks, DateTime<Utc>)>,
    /// Last fetch attempt, successful or not (drives the backoff).
    last_attempt: Option<DateTime<Utc>>,
    /// Last fetch forced by an unknown `kid` (drives its rate limit, which
    /// only spaces forced fetches: a rotation right after a scheduled fetch
    /// is still picked up at once).
    last_forced: Option<DateTime<Utc>>,
    /// Failed fetches since the last success.
    consecutive_failures: u32,
}

/// Why a refresh is wanted.
enum Trigger<'a> {
    /// The cached set is older than the refresh interval (or missing).
    Expired,
    /// A token used this `kid`, which the cached set does not contain.
    UnknownKid(&'a str),
}

/// Cache of the identity provider's signing keys (JWKS).
///
/// - Keys younger than `refresh_interval_secs` are served from memory.
/// - Older keys trigger one refresh; concurrent callers wait for that single
///   fetch instead of fetching themselves.
/// - A token with an unknown `kid` (e.g. after key rotation) forces a
///   refresh at once, at most every `UNKNOWN_KID_REFRESH_INTERVAL_SECS`.
/// - Fetches time out (`DEFAULT_FETCH_TIMEOUT`). After a failure, further
///   attempts back off (1 s, 2 s, 4 s … up to 60 s) and the last good keys
///   keep being served for up to `max_stale_secs` after they were fetched;
///   past that, or with no keys at all, validation fails with
///   `JwksNotAvailable` (503).
pub struct JwksCache {
    jwks_url: String,
    client: reqwest::Client,
    refresh_interval_secs: u64,
    max_stale_secs: u64,
    state: RwLock<CacheState>,
    /// Held for the duration of a fetch: one fetch at a time.
    refresh_lock: Mutex<()>,
}

impl JwksCache {
    pub fn new(jwks_url: String, refresh_interval_secs: u64) -> Self {
        Self {
            jwks_url,
            client: Self::http_client(DEFAULT_FETCH_TIMEOUT),
            refresh_interval_secs,
            max_stale_secs: DEFAULT_MAX_STALE_SECS,
            state: RwLock::new(CacheState::default()),
            refresh_lock: Mutex::new(()),
        }
    }

    /// How long the last good keys may be used while fetching fails.
    pub fn with_max_stale_secs(mut self, secs: u64) -> Self {
        self.max_stale_secs = secs;
        self
    }

    /// Override the fetch timeout (tests).
    pub fn with_fetch_timeout(mut self, timeout: Duration) -> Self {
        self.client = Self::http_client(timeout);
        self
    }

    fn http_client(timeout: Duration) -> reqwest::Client {
        reqwest::Client::builder()
            // Never follow redirects: the configured URL is the only target
            // (a redirect could downgrade to http or leave the trusted host).
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT.min(timeout))
            .timeout(timeout)
            .build()
            .expect("HTTP client (TLS backend) must initialize")
    }

    /// Fetch the keys once at startup. A failure is logged, not fatal: the
    /// first request retries (subject to the backoff).
    pub async fn initialize(&self) -> Result<(), AuthError> {
        info!("Initializing JWKS cache from {}", self.jwks_url);
        if let Err(e) = self.refresh(Trigger::Expired).await {
            warn!("Failed to initialize JWKS cache: {}", e);
        }
        Ok(())
    }

    /// The key set to validate with: fresh if possible, otherwise the last
    /// good one within `max_stale_secs`.
    pub async fn get_jwks(&self) -> Result<Jwks, AuthError> {
        let now = Utc::now();
        if let Some(jwks) = self.cached(now, self.refresh_interval_secs).await {
            crate::metrics::JWKS_CACHE_HITS.inc();
            return Ok(jwks);
        }

        let refreshed = self.refresh(Trigger::Expired).await;
        let now = Utc::now();
        if let Some(jwks) = self.cached(now, self.refresh_interval_secs).await {
            return Ok(jwks);
        }
        if let Some(jwks) = self.cached(now, self.max_stale_secs).await {
            warn!("JWKS refresh unavailable; using the last good key set");
            crate::metrics::JWKS_STALE_SERVED.inc();
            return Ok(jwks);
        }
        Err(match refreshed {
            Err(e) => e,
            Ok(()) => AuthError::JwksNotAvailable,
        })
    }

    /// The cached key set if it was fetched less than `max_age_secs` ago.
    async fn cached(&self, now: DateTime<Utc>, max_age_secs: u64) -> Option<Jwks> {
        let state = self.state.read().await;
        let (jwks, fetched_at) = state.jwks.as_ref()?;
        let age = now.signed_duration_since(*fetched_at).num_seconds();
        crate::metrics::JWKS_CACHE_STALENESS.set(age as f64);
        (age < max_age_secs as i64).then(|| jwks.clone())
    }

    /// Fetch the key set, once at a time, honouring the backoff and the
    /// unknown-`kid` rate limit. Returns `Ok` when no fetch was needed.
    async fn refresh(&self, trigger: Trigger<'_>) -> Result<(), AuthError> {
        // An unknown `kid` never waits for a fetch already running: under a
        // flood of such tokens, a slow fetch would otherwise hold every
        // connection open. The scheduled refresh waits as before.
        let _one_at_a_time = match trigger {
            Trigger::UnknownKid(_) => match self.refresh_lock.try_lock() {
                Ok(guard) => guard,
                Err(_) => {
                    crate::metrics::JWKS_REFRESH_RATE_LIMITED.inc();
                    return Err(AuthError::JwksNotAvailable);
                }
            },
            Trigger::Expired => self.refresh_lock.lock().await,
        };
        let now = Utc::now();
        {
            let state = self.state.read().await;
            // Someone else may have refreshed while we waited for the lock.
            let satisfied = match (&trigger, &state.jwks) {
                (Trigger::Expired, Some((_, fetched_at))) => {
                    now.signed_duration_since(*fetched_at).num_seconds()
                        < self.refresh_interval_secs as i64
                }
                (Trigger::UnknownKid(kid), Some((jwks, _))) => {
                    jwks.keys.iter().any(|k| k.kid.as_deref() == Some(*kid))
                }
                (_, None) => false,
            };
            if satisfied {
                return Ok(());
            }
            let since =
                |t: Option<DateTime<Utc>>| t.map(|t| now.signed_duration_since(t).num_seconds());
            let backing_off = since(state.last_attempt)
                .is_some_and(|s| s < backoff_secs(state.consecutive_failures));
            let forced_too_soon = matches!(trigger, Trigger::UnknownKid(_))
                && since(state.last_forced).is_some_and(|s| s < UNKNOWN_KID_REFRESH_INTERVAL_SECS);
            if backing_off || forced_too_soon {
                debug!("JWKS refresh skipped (backoff or unknown-kid rate limit)");
                crate::metrics::JWKS_REFRESH_RATE_LIMITED.inc();
                return Err(AuthError::JwksNotAvailable);
            }
        }
        if matches!(trigger, Trigger::UnknownKid(_)) {
            self.state.write().await.last_forced = Some(now);
        }

        info!("Fetching JWKS from {}", self.jwks_url);
        crate::metrics::JWKS_FETCH_TOTAL.inc();
        let fetched = self.fetch_jwks().await;
        let mut state = self.state.write().await;
        state.last_attempt = Some(Utc::now());
        match fetched {
            Ok(jwks) => {
                state.jwks = Some((jwks, Utc::now()));
                state.consecutive_failures = 0;
                Ok(())
            }
            Err(e) => {
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                crate::metrics::JWKS_FETCH_FAILURES.inc();
                warn!(
                    "JWKS fetch failed ({} in a row): {}",
                    state.consecutive_failures, e
                );
                Err(e)
            }
        }
    }

    async fn fetch_jwks(&self) -> Result<Jwks, AuthError> {
        let response = self
            .client
            .get(&self.jwks_url)
            .send()
            .await
            .map_err(|e| AuthError::JwksFetchFailed(e.to_string()))?;

        if !response.status().is_success() {
            return Err(AuthError::JwksFetchFailed(format!(
                "JWKS endpoint returned status: {}",
                response.status()
            )));
        }

        response
            .json()
            .await
            .map_err(|e| AuthError::JwksParseFailed(e.to_string()))
    }

    pub async fn get_decoding_key(&self, kid: &str) -> Result<(DecodingKey, Algorithm), AuthError> {
        let jwks = self.get_jwks().await?;

        let jwk = jwks
            .keys
            .iter()
            // Only signing keys: a key published for encryption (`use: enc`)
            // never verifies a token. Keys without `use` are accepted.
            .find(|k| k.kid.as_deref() == Some(kid) && k.use_.as_deref().is_none_or(|u| u == "sig"))
            .ok_or_else(|| AuthError::UnknownKeyId(kid.to_string()))?;

        // Without an `alg`, infer it from the key (it used to default to
        // RS256 for every key type).
        let inferred = match (jwk.kty.as_str(), jwk.crv.as_deref()) {
            ("EC", Some("P-384")) => "ES384",
            ("EC", _) => "ES256",
            ("OKP", _) => "EdDSA",
            _ => "RS256",
        };
        let alg = match jwk.alg.as_deref().unwrap_or(inferred) {
            "RS256" => Algorithm::RS256,
            "RS384" => Algorithm::RS384,
            "RS512" => Algorithm::RS512,
            "ES256" => Algorithm::ES256,
            "ES384" => Algorithm::ES384,
            "EdDSA" => Algorithm::EdDSA,
            other => return Err(AuthError::UnsupportedAlgorithm(other.to_string())),
        };

        let decoding_key =
            match jwk.kty.as_str() {
                "RSA" => {
                    let n = jwk.n.as_ref().ok_or_else(|| {
                        AuthError::InvalidKey("Missing 'n' in RSA JWK".to_string())
                    })?;
                    let e = jwk.e.as_ref().ok_or_else(|| {
                        AuthError::InvalidKey("Missing 'e' in RSA JWK".to_string())
                    })?;
                    DecodingKey::from_rsa_components(n, e)
                        .map_err(|e| AuthError::InvalidKey(format!("Invalid RSA key: {}", e)))?
                }
                "EC" => {
                    let x = jwk.x.as_ref().ok_or_else(|| {
                        AuthError::InvalidKey("Missing 'x' in EC JWK".to_string())
                    })?;
                    let y = jwk.y.as_ref().ok_or_else(|| {
                        AuthError::InvalidKey("Missing 'y' in EC JWK".to_string())
                    })?;
                    let crv = jwk.crv.as_ref().ok_or_else(|| {
                        AuthError::InvalidKey("Missing 'crv' in EC JWK".to_string())
                    })?;
                    // The curve must be the one the algorithm uses (only
                    // P-256 was accepted, so ES384 keys always failed).
                    match (alg, crv.as_str()) {
                        (Algorithm::ES256, "P-256") | (Algorithm::ES384, "P-384") => {
                            DecodingKey::from_ec_components(x, y).map_err(|e| {
                                AuthError::InvalidKey(format!("Invalid EC key: {}", e))
                            })?
                        }
                        (_, "P-256" | "P-384") => {
                            return Err(AuthError::InvalidKey(format!(
                                "EC key on {crv} cannot be used with {alg:?}"
                            )));
                        }
                        _ => return Err(AuthError::UnsupportedCurve(crv.to_string())),
                    }
                }
                "OKP" => {
                    let x = jwk.x.as_ref().ok_or_else(|| {
                        AuthError::InvalidKey("Missing 'x' in OKP JWK".to_string())
                    })?;
                    DecodingKey::from_ed_components(x)
                        .map_err(|e| AuthError::InvalidKey(format!("Invalid OKP key: {}", e)))?
                }
                other => return Err(AuthError::UnsupportedKeyType(other.to_string())),
            };

        Ok((decoding_key, alg))
    }

    /// Refresh at once if `kid` is not in the cached set (key rotation),
    /// at most every `UNKNOWN_KID_REFRESH_INTERVAL_SECS`. It used to go
    /// through `get_jwks`, which returned the cached set while it was fresh,
    /// so a rotated key was rejected for up to the refresh interval.
    pub async fn refresh_on_unknown_kid(&self, kid: &str) -> Result<(), AuthError> {
        {
            let state = self.state.read().await;
            if let Some((jwks, _)) = state.jwks.as_ref()
                && jwks.keys.iter().any(|k| k.kid.as_deref() == Some(kid))
            {
                return Ok(());
            }
        }
        self.refresh(Trigger::UnknownKid(kid)).await
    }
}

/// Seconds to wait after `failures` consecutive failed fetches: 0, then
/// 1, 2, 4 … capped at 60.
pub(crate) fn backoff_secs(failures: u32) -> i64 {
    match failures {
        0 => 0,
        n => (1i64 << (n - 1).min(6)).min(MAX_BACKOFF_SECS),
    }
}
