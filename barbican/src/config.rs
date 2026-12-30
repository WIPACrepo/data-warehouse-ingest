use serde::Deserialize;
use std::env;

/// Application configuration loaded from environment variables
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    // HTTP Server
    pub bind_address: String,

    // MongoDB
    pub mongodb_uri: String,
    pub mongodb_database: String,
    pub mongodb_inbox_collection: String,

    // Keycloak authentication is *not* parsed here: it is loaded by
    // `common::AuthConfig::from_env_prefixed("BARBICAN")` (decision D10), which
    // reads `BARBICAN_KEYCLOAK_*`, `BARBICAN_ALLOWED_ALGORITHMS`, etc.

    // Citadel Integration. The Bearer token for Citadel is configured via
    // `common::ServiceTokenSource::from_env("BARBICAN", "CITADEL", ..)`:
    // BARBICAN_CITADEL_CLIENT_ID/_CLIENT_SECRET or _SERVICE_TOKEN_FILE.
    pub citadel_api_url: String,
    /// Total time a publish/delete/create trigger may wait for Citadel,
    /// retries included (`BARBICAN_CITADEL_API_TIMEOUT_SECS`, default 30).
    /// Keep it above Citadel's `CITADEL_REQUEST_TIMEOUT_SECS` (default 25)
    /// so Barbican receives Citadel's answer.
    pub citadel_api_timeout_secs: u64,
    /// Request timeout for Barbican's own HTTP routes
    /// (`BARBICAN_REQUEST_TIMEOUT_SECS`, default 45). Must exceed
    /// `citadel_api_timeout_secs`, since publish/delete wait for Citadel.
    pub request_timeout_secs: u64,
    pub citadel_api_retry_max: u32,

    // Observability
    pub prometheus_port: u16,

    // Inbox ownership (DESIGN_GOALS F11). The owner's POSIX ids come from
    // these token claims (an LDAP mapper in Keycloak).
    /// Claim holding the user's numeric uid (`BARBICAN_UID_CLAIM`, default
    /// `uidNumber`).
    pub uid_claim: String,
    /// Claim holding the user's numeric primary gid (`BARBICAN_GID_CLAIM`,
    /// default `gidNumber`).
    pub gid_claim: String,
    /// Lowest uid/gid accepted for an owner (`BARBICAN_MIN_UID`, default
    /// 1000, at least 1). Keeps root and system accounts from owning inbox
    /// directories.
    pub min_uid: u32,
    /// Highest uid/gid accepted (`BARBICAN_MAX_UID`, default 65533). The
    /// reserved ids (`common::ids::RESERVED_IDS`) are refused regardless.
    pub max_uid: u32,

    /// Destinations an inbox may publish into (`BARBICAN_DESTINATIONS`,
    /// comma-separated; default `warehouse`). Must match Citadel's names.
    pub destinations: Vec<String>,
    /// Used when a create names no destination
    /// (`BARBICAN_DEFAULT_DESTINATION`, default `warehouse`; one of
    /// `destinations`).
    pub default_destination: String,
}

impl Config {
    /// The accepted owner ids (`common::ids`).
    pub fn owner_ids(&self) -> common::ids::IdRange {
        common::ids::IdRange {
            min: self.min_uid,
            max: self.max_uid,
        }
    }
}

impl Default for Config {
    /// Built-in defaults only — no environment access (tests rely on this).
    fn default() -> Self {
        Self {
            bind_address: "127.0.0.1:8080".to_string(),
            mongodb_uri: "mongodb://localhost:27017".to_string(),
            mongodb_database: "data_warehouse".to_string(),
            mongodb_inbox_collection: "inboxes".to_string(),
            citadel_api_url: "http://citadel:8081".to_string(),
            citadel_api_timeout_secs: 30,
            request_timeout_secs: 45,
            citadel_api_retry_max: 3,
            prometheus_port: 9091,
            uid_claim: "uidNumber".to_string(),
            gid_claim: "gidNumber".to_string(),
            min_uid: common::ids::DEFAULT_MIN_ID,
            max_uid: common::ids::DEFAULT_MAX_ID,
            destinations: vec!["warehouse".to_string()],
            default_destination: "warehouse".to_string(),
        }
    }
}

impl Config {
    /// Load configuration from environment variables (`BARBICAN_*`).
    ///
    /// Auth settings are loaded separately via
    /// `common::AuthConfig::from_env_prefixed("BARBICAN")`; the Citadel
    /// service token via `common::ServiceTokenSource::from_env`.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| env::var(name).ok())
    }

    /// Defaults overridden by any variables `lookup` returns. Malformed
    /// numbers are an error naming the variable (they used to fall back to
    /// the default silently).
    pub fn from_lookup<F>(lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        fn parse<T: std::str::FromStr>(name: &str, raw: String) -> Result<T, ConfigError> {
            raw.trim()
                .parse()
                .map_err(|_| ConfigError::InvalidValue(name.to_string(), raw))
        }

        let mut config = Self::default();
        if let Some(v) = lookup("BARBICAN_BIND_ADDRESS") {
            config.bind_address = v;
        }
        if let Some(v) = lookup("BARBICAN_MONGODB_URI") {
            config.mongodb_uri = v;
        }
        if let Some(v) = lookup("BARBICAN_MONGODB_DATABASE") {
            config.mongodb_database = v;
        }
        if let Some(v) = lookup("BARBICAN_MONGODB_INBOX_COLLECTION") {
            config.mongodb_inbox_collection = v;
        }
        if let Some(v) = lookup("BARBICAN_CITADEL_API_URL") {
            config.citadel_api_url = v;
        }
        if let Some(v) = lookup("BARBICAN_CITADEL_API_TIMEOUT_SECS") {
            config.citadel_api_timeout_secs = parse("BARBICAN_CITADEL_API_TIMEOUT_SECS", v)?;
        }
        if let Some(v) = lookup("BARBICAN_CITADEL_API_RETRY_MAX") {
            config.citadel_api_retry_max = parse("BARBICAN_CITADEL_API_RETRY_MAX", v)?;
        }
        if let Some(v) = lookup("BARBICAN_PROMETHEUS_PORT") {
            config.prometheus_port = parse("BARBICAN_PROMETHEUS_PORT", v)?;
        }
        if let Some(v) = lookup("BARBICAN_REQUEST_TIMEOUT_SECS") {
            config.request_timeout_secs = parse("BARBICAN_REQUEST_TIMEOUT_SECS", v)?;
        }
        if let Some(v) = lookup("BARBICAN_UID_CLAIM") {
            config.uid_claim = v.trim().to_string();
        }
        if let Some(v) = lookup("BARBICAN_GID_CLAIM") {
            config.gid_claim = v.trim().to_string();
        }
        if let Some(v) = lookup("BARBICAN_MIN_UID") {
            config.min_uid = parse("BARBICAN_MIN_UID", v)?;
        }
        if let Some(v) = lookup("BARBICAN_MAX_UID") {
            config.max_uid = parse("BARBICAN_MAX_UID", v)?;
        }
        if let Some(v) = lookup("BARBICAN_DESTINATIONS") {
            config.destinations = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
        }
        if let Some(v) = lookup("BARBICAN_DEFAULT_DESTINATION") {
            config.default_destination = v.trim().to_string();
        }
        if config.destinations.is_empty() {
            return Err(ConfigError::InvalidValue(
                "BARBICAN_DESTINATIONS".to_string(),
                "must name at least one destination".to_string(),
            ));
        }
        for name in &config.destinations {
            common::warehouse::check_destination_name(name)
                .map_err(|e| ConfigError::InvalidValue("BARBICAN_DESTINATIONS".to_string(), e))?;
        }
        if !config.destinations.contains(&config.default_destination) {
            return Err(ConfigError::InvalidValue(
                "BARBICAN_DEFAULT_DESTINATION".to_string(),
                format!(
                    "'{}' is not one of BARBICAN_DESTINATIONS",
                    config.default_destination
                ),
            ));
        }
        for (name, value) in [
            ("BARBICAN_UID_CLAIM", &config.uid_claim),
            ("BARBICAN_GID_CLAIM", &config.gid_claim),
        ] {
            if value.is_empty() {
                return Err(ConfigError::InvalidValue(
                    name.to_string(),
                    "must name a token claim".to_string(),
                ));
            }
        }
        // 0 would let a token make root the owner of an inbox directory.
        common::ids::IdRange::new(config.min_uid, config.max_uid).map_err(|e| {
            ConfigError::InvalidValue("BARBICAN_MIN_UID / BARBICAN_MAX_UID".to_string(), e)
        })?;
        // A trigger must finish before the request carrying it is cut off,
        // or the user gets a 504 while the operation starts.
        if config.request_timeout_secs <= config.citadel_api_timeout_secs {
            return Err(ConfigError::InvalidValue(
                "BARBICAN_REQUEST_TIMEOUT_SECS".to_string(),
                format!(
                    "{} must exceed BARBICAN_CITADEL_API_TIMEOUT_SECS ({})",
                    config.request_timeout_secs, config.citadel_api_timeout_secs
                ),
            ));
        }
        // A typo used to surface only as failed Citadel calls; https outside
        // testing mode (service tokens travel on this connection).
        common::config::check_service_url(
            "BARBICAN_CITADEL_API_URL",
            &config.citadel_api_url,
            common::config::is_testing_mode(&lookup),
        )
        .map_err(|e| ConfigError::InvalidValue("BARBICAN_CITADEL_API_URL".to_string(), e))?;
        Ok(config)
    }
}

/// Configuration errors
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Missing required environment variable: {0}")]
    MissingRequired(String),

    #[error("Invalid value for {0}: {1}")]
    InvalidValue(String, String),

    #[error("Configuration validation failed: {0}")]
    ValidationFailed(String),
}
