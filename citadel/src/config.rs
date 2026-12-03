//! Citadel configuration from environment variables

use std::path::PathBuf;
use thiserror::Error;

/// Inbox-specific transfer configuration with security-hardened defaults.
#[derive(Debug, Clone)]
pub struct InboxConfig {
    /// Roots that symlinks pointing outside an inbox may resolve into
    /// (architecture decision 27). Empty: every external symlink is refused.
    /// With the Kubernetes executor these are the link-source mount paths of
    /// `CITADEL_KUBE_JOB_VOLUMES_FILE`; otherwise
    /// `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` (comma-separated).
    pub external_symlink_roots: Vec<PathBuf>,
    pub max_recursion_depth: u32,
    pub max_errors_before_fail: u32,
    pub max_path_length: Option<usize>,
    pub max_total_files: Option<u64>,
    pub max_total_symlinks: Option<u32>,
    pub max_symlink_depth: Option<u32>,
    pub max_symlink_references: Option<u32>,
    pub atomic_transfer: bool,
    pub pre_transfer_integrity_scan: bool,
    /// Most bytes one publish may write into the warehouse
    /// (`CITADEL_INBOX_MAX_TOTAL_BYTES`). Required in production mode;
    /// `None` (unlimited) only in testing mode. Architecture decision 26.
    pub max_total_bytes: Option<u64>,
    /// Headroom over an inbox's declared size, in percent
    /// (`CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT`, default 10).
    pub declared_size_tolerance_percent: u32,
    /// The declared size of the inbox being published. Not configuration:
    /// `citadel-job` sets it per publish from `INBOX_DECLARED_BYTES`; `None`
    /// when the inbox declared no size.
    pub declared_size: Option<u64>,
}

impl Default for InboxConfig {
    fn default() -> Self {
        Self {
            external_symlink_roots: Vec::new(),
            max_recursion_depth: 25,
            max_errors_before_fail: 1,
            max_path_length: Some(4096),
            max_total_files: Some(100_000),
            max_total_symlinks: Some(1_000),
            max_symlink_depth: Some(10),
            max_symlink_references: Some(10),
            atomic_transfer: true,
            pre_transfer_integrity_scan: true,
            max_total_bytes: None,
            declared_size_tolerance_percent: 10,
            declared_size: None,
        }
    }
}

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("Missing required environment variable: {0}")]
    MissingEnvVar(String),
    #[error("Invalid configuration value for {0}: {1}")]
    InvalidValue(String, String),
}

/// Whether inboxes are owned by their users on the storage
/// (`CITADEL_INBOX_OWNERSHIP`, DESIGN_GOALS F11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxOwnership {
    /// Inbox directories are owned by their user; jobs take ownership of an
    /// inbox before publishing or deleting it. The default, and the only
    /// value allowed in production mode.
    Enforce,
    /// No ownership changes: directories stay owned by the service account
    /// and jobs skip the take-over. Testing mode (`CI_TESTING`) only, for
    /// development and CI without privileges.
    Off,
}

impl InboxOwnership {
    /// The value used in `CITADEL_INBOX_OWNERSHIP`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Off => "off",
        }
    }
}

/// Parse `CITADEL_INBOX_OWNERSHIP`; `off` only in testing mode.
pub fn parse_inbox_ownership(val: &str, testing_mode: bool) -> Result<InboxOwnership, ConfigError> {
    let invalid = |why: &str| {
        Err(ConfigError::InvalidValue(
            "CITADEL_INBOX_OWNERSHIP".to_string(),
            format!("'{val}': {why}"),
        ))
    };
    match val.trim().to_ascii_lowercase().as_str() {
        "enforce" => Ok(InboxOwnership::Enforce),
        "off" if testing_mode => Ok(InboxOwnership::Off),
        "off" => invalid("'off' is only allowed in testing mode (CI_TESTING)"),
        _ => invalid("expected 'enforce' or 'off'"),
    }
}

/// Parse a service uid/gid: a number, not 0 (root must not own the data).
pub fn parse_service_id(name: &str, val: &str) -> Result<u32, ConfigError> {
    match val.trim().parse::<u32>() {
        Ok(id) if id > 0 => Ok(id),
        _ => Err(ConfigError::InvalidValue(
            name.to_string(),
            format!("'{val}' must be a non-zero numeric id"),
        )),
    }
}

/// A path usable as an external-symlink root or link-source mount path:
/// absolute, only plain components (no `.`/`..`), not `/`, and no `,` (the
/// roots travel to jobs as a comma-separated list).
pub fn check_plain_absolute(path: &std::path::Path) -> Result<(), String> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(format!("{path:?} must be absolute"));
    }
    if path
        .components()
        .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
        || path.to_string_lossy().contains("/./")
        || path.to_string_lossy().ends_with("/.")
    {
        return Err(format!("{path:?} must contain only plain path segments"));
    }
    if path.parent().is_none() {
        return Err("'/' cannot be a root".to_string());
    }
    if path.to_string_lossy().contains(',') {
        return Err(format!("{path:?} must not contain ','"));
    }
    Ok(())
}

/// Parse `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` (comma-separated paths).
pub fn parse_external_roots(val: &str) -> Result<Vec<PathBuf>, ConfigError> {
    val.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let path = PathBuf::from(s);
            check_plain_absolute(&path).map(|()| path).map_err(|e| {
                ConfigError::InvalidValue("CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS".to_string(), e)
            })
        })
        .collect()
}

/// Parse `CITADEL_DESTINATIONS`: `name=/path` pairs, comma-separated.
pub fn parse_destinations(
    val: &str,
) -> Result<std::collections::BTreeMap<String, PathBuf>, ConfigError> {
    let invalid = |why: String| ConfigError::InvalidValue("CITADEL_DESTINATIONS".to_string(), why);
    let mut out = std::collections::BTreeMap::new();
    for item in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (name, path) = item
            .split_once('=')
            .ok_or_else(|| invalid(format!("'{item}' is not name=/path")))?;
        if out
            .insert(name.trim().to_string(), PathBuf::from(path.trim()))
            .is_some()
        {
            return Err(invalid(format!(
                "destination '{}' named twice",
                name.trim()
            )));
        }
    }
    Ok(out)
}

/// Paths an external-symlink root may not equal, contain or lie inside:
/// Citadel's own data and secrets in job pods.
pub const RESERVED_JOB_PATHS: [&str; 2] = ["/etc/citadel", "/run/citadel"];

/// Parse `CITADEL_INBOX_MAX_TOTAL_BYTES`: a positive number of bytes.
pub fn parse_max_total_bytes(val: &str) -> Result<u64, ConfigError> {
    match val.trim().parse::<u64>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(ConfigError::InvalidValue(
            "CITADEL_INBOX_MAX_TOTAL_BYTES".to_string(),
            format!("'{val}' must be a positive number of bytes"),
        )),
    }
}

/// Job executor type
#[derive(Debug, Clone, PartialEq)]
pub enum JobExecutorType {
    Kubernetes,
    Mock,
}

impl std::fmt::Display for JobExecutorType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobExecutorType::Kubernetes => write!(f, "kubernetes"),
            JobExecutorType::Mock => write!(f, "mock"),
        }
    }
}

/// Citadel service configuration
#[derive(Debug, Clone)]
pub struct CitadelConfig {
    // HTTP Server
    pub bind_address: String,
    pub prometheus_port: u16,

    // Storage paths
    pub inbox_base_path: PathBuf,

    // MongoDB
    pub mongodb_uri: String,
    pub mongodb_database: String,
    /// Shared inbox collection (`CITADEL_MONGODB_INBOX_COLLECTION`, default
    /// `inboxes`). Must match Barbican's `BARBICAN_MONGODB_INBOX_COLLECTION`.
    /// Citadel only: job pods have no database access.
    pub mongodb_inbox_collection: String,

    // Keycloak / JWT settings are *not* parsed here: they are loaded by
    // `common::AuthConfig::from_env_prefixed("CITADEL")` (decision D10), which
    // reads `CITADEL_KEYCLOAK_*`, `CITADEL_ALLOWED_ALGORITHMS`, etc.

    // Job execution
    pub job_executor: JobExecutorType,
    pub kube_config_path: Option<PathBuf>,
    pub kube_namespace: String,
    /// Job pod volumes (`CITADEL_KUBE_JOB_VOLUMES_FILE`): the inbox and
    /// warehouse volumes and the read-only link sources. Required with the
    /// Kubernetes executor. Architecture decision 27.
    pub kube_job_volumes: Option<crate::jobs::executor::job_volumes::JobVolumes>,
    /// Base URL job pods use to reach Citadel's job routes, e.g.
    /// `http://citadel.data-warehouse.svc.cluster.local:8081`
    /// (`CITADEL_KUBE_CALLBACK_BASE_URL`). Required with the Kubernetes
    /// executor; it replaced a hard-coded `citadel.citadel.svc` host.
    pub kube_callback_base_url: Option<String>,
    pub job_image: String,
    pub job_binary: String,
    pub job_max_duration_secs: u64,

    // Transfer settings
    pub transfer_parallelism: usize,
    pub transfer_chunk_size_mb: usize,

    // Inbox security settings (nested)
    pub inbox: InboxConfig,

    // Callback authentication
    pub job_callback_secret_file: PathBuf,

    // Warehouse protection
    /// Where publishes land, by destination name (architecture decision 28):
    /// the job volumes file's `destinations` with Kubernetes, else
    /// `CITADEL_DESTINATIONS` (`name=/path,...`; default
    /// `warehouse=./data/protected`). Must match Barbican's names.
    pub destinations: std::collections::BTreeMap<String, PathBuf>,
    /// **In a job**: the path of the destination this publish writes into
    /// (`CITADEL_PROTECTED_BASE_PATH`, set per job by the executor). The
    /// transfer validates containment against it. Unused by the service.
    pub protected_base_path: PathBuf,

    // Inbox ownership (DESIGN_GOALS F11)
    /// `CITADEL_INBOX_OWNERSHIP` (default `enforce`; `off` only in testing
    /// mode).
    pub inbox_ownership: InboxOwnership,
    /// uid of Citadel's service account (`CITADEL_SERVICE_UID`, default
    /// 1000): owns inboxes taken over by a job, the published data, and is
    /// the job pods' `runAsUser`.
    pub service_uid: u32,
    /// gid of the service account (`CITADEL_SERVICE_GID`, default 1000).
    pub service_gid: u32,
    /// Uids the take-over accepts as an inbox owner (`CITADEL_OWNER_MIN_ID` /
    /// `CITADEL_OWNER_MAX_ID`, defaults 1000 / 65533; reserved ids always
    /// refused, `common::ids`). Should match Barbican's
    /// `BARBICAN_MIN_UID` / `BARBICAN_MAX_UID` and the setuid helper's config.
    pub owner_ids: common::ids::IdRange,
    /// The setuid helper that chowns a new inbox to its owner
    /// (`CITADEL_MKINBOX_PATH`, default `/usr/local/bin/citadel-mkinbox`;
    /// `storage::mkinbox`). Used only with ownership enforced.
    pub mkinbox_path: PathBuf,

    // Barbican API coordination
    pub barbican_api_url: String,
    pub barbican_api_retry_max: u32,
    pub barbican_api_retry_backoff_ms: u64,
    pub barbican_api_timeout_secs: u64,
    /// Consecutive failed Barbican calls (each after its retries) that open
    /// the circuit breaker (`CITADEL_BARBICAN_BREAKER_THRESHOLD`, default 5).
    /// It used to be `barbican_api_retry_max`, so lowering retries for the
    /// timeout budget also made the breaker trip after 2 failures.
    pub barbican_breaker_threshold: u32,
    /// Request timeout for Citadel's HTTP routes
    /// (`CITADEL_REQUEST_TIMEOUT_SECS`, default 25). Must exceed the worst
    /// case of a Barbican call (`barbican_call_budget_secs`), since the
    /// create/publish/delete routes wait for Barbican's `*/start`; keep it
    /// below Barbican's `BARBICAN_CITADEL_API_TIMEOUT_SECS` (30).
    pub request_timeout_secs: u64,

    // Polling intervals
    /// Service-side: cadence of the background K8s job-status poller
    /// (`polling/job_status.rs`). `CITADEL_JOB_STATUS_POLL_INTERVAL_SECS`.
    pub job_status_poll_interval_secs: u64,
    /// Service-side: how long a `cancelling` job may wait for its own
    /// callback before the poller marks it `cancelled` and tells Barbican
    /// (`CITADEL_JOB_CANCEL_GRACE_SECS`, default 60).
    /// Kubernetes gives a pod 30 s after SIGTERM; the rest is callback time.
    pub job_cancel_grace_secs: u64,
    pub progress_update_interval_secs: u64,

    // Queue rate limits
    pub queue_publish_rate_limit: usize,
    pub queue_delete_rate_limit: usize,
    pub queue_publish_cpu_limit: String,
    pub queue_publish_memory_limit: String,
    pub queue_delete_cpu_limit: String,
    pub queue_delete_memory_limit: String,

    // Integration retries
    pub catalog_notify_retry_max: u32,
    pub catalog_notify_retry_backoff_ms: u64,
    pub catalog_notify_timeout_secs: u64,
    pub lta_notify_retry_max: u32,
    pub lta_notify_retry_backoff_ms: u64,
    pub lta_notify_timeout_secs: u64,
}

impl Default for CitadelConfig {
    fn default() -> Self {
        Self {
            bind_address: "127.0.0.1:8081".to_string(),
            prometheus_port: 9090,
            inbox_base_path: PathBuf::from("./data/inboxes"),
            destinations: [("warehouse".to_string(), PathBuf::from("./data/protected"))].into(),
            protected_base_path: PathBuf::from("./data/protected"),
            mongodb_uri: "mongodb://localhost:27017".to_string(),
            mongodb_database: "data_warehouse".to_string(),
            mongodb_inbox_collection: crate::db::COLLECTION_INBOXES.to_string(),
            job_executor: JobExecutorType::Kubernetes,
            kube_config_path: None,
            kube_namespace: "citadel-jobs".to_string(),
            kube_job_volumes: None,
            kube_callback_base_url: None,
            job_image: "citadel:latest".to_string(),
            job_binary: "citadel-job".to_string(),
            job_max_duration_secs: 86400,
            transfer_parallelism: 4,
            transfer_chunk_size_mb: 16,
            inbox: InboxConfig::default(),
            job_callback_secret_file: PathBuf::from("/etc/citadel/secrets/callback-secret"),
            inbox_ownership: InboxOwnership::Enforce,
            service_uid: 1000,
            service_gid: 1000,
            owner_ids: common::ids::IdRange::default(),
            mkinbox_path: PathBuf::from("/usr/local/bin/citadel-mkinbox"),
            barbican_api_url: "http://barbican:8080".to_string(),
            // Retries and timeout are sized so Citadel's worst case for one
            // Barbican call, (2 + 1) x 5 s + 1 s + 2 s backoff ~= 18 s, stays
            // well inside Barbican's 30 s trigger timeout
            // (BARBICAN_CITADEL_API_TIMEOUT_SECS): Barbican waits for
            // Citadel's start sequence on publish/delete (D-B1.2).
            barbican_api_retry_max: 2,
            barbican_api_retry_backoff_ms: 1000,
            barbican_api_timeout_secs: 5,
            barbican_breaker_threshold: 5,
            request_timeout_secs: 25,
            job_status_poll_interval_secs: 30,
            job_cancel_grace_secs: 60,
            progress_update_interval_secs: 30,
            queue_publish_rate_limit: 10,
            queue_delete_rate_limit: 20,
            queue_publish_cpu_limit: "2".to_string(),
            queue_publish_memory_limit: "4Gi".to_string(),
            queue_delete_cpu_limit: "1".to_string(),
            queue_delete_memory_limit: "2Gi".to_string(),
            catalog_notify_retry_max: 3,
            catalog_notify_retry_backoff_ms: 5000,
            catalog_notify_timeout_secs: 30,
            lta_notify_retry_max: 3,
            lta_notify_retry_backoff_ms: 5000,
            lta_notify_timeout_secs: 30,
        }
    }
}

impl CitadelConfig {
    /// Load configuration from environment variables
    pub fn from_env() -> Result<Self, ConfigError> {
        let mut config = Self::default();

        // Override with environment variables
        if let Ok(val) = std::env::var("CITADEL_BIND_ADDRESS") {
            config.bind_address = val;
        }
        if let Ok(val) = std::env::var("CITADEL_PROMETHEUS_PORT") {
            config.prometheus_port = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_PROMETHEUS_PORT".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_BASE_PATH") {
            config.inbox_base_path = PathBuf::from(val);
        }
        if let Ok(val) = std::env::var("CITADEL_PROTECTED_BASE_PATH") {
            config.protected_base_path = PathBuf::from(val);
        }
        if let Ok(val) = std::env::var("CITADEL_DESTINATIONS") {
            config.destinations = parse_destinations(&val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_MONGODB_URI") {
            config.mongodb_uri = val;
        }
        if let Ok(val) = std::env::var("CITADEL_MONGODB_DATABASE") {
            config.mongodb_database = val;
        }
        if let Ok(val) = std::env::var("CITADEL_MONGODB_INBOX_COLLECTION") {
            config.mongodb_inbox_collection = parse_inbox_collection(&val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_JOB_EXECUTOR") {
            config.job_executor = parse_job_executor(&val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_KUBE_CONFIG_PATH") {
            config.kube_config_path = Some(PathBuf::from(val));
        }
        if let Ok(val) = std::env::var("CITADEL_KUBE_NAMESPACE") {
            config.kube_namespace = val;
        }
        for removed in ["CITADEL_KUBE_INBOX_PVC", "CITADEL_KUBE_PROTECTED_PVC"] {
            if std::env::var_os(removed).is_some() {
                return Err(ConfigError::InvalidValue(
                    removed.to_string(),
                    "is no longer supported: describe job pod volumes in \
                     CITADEL_KUBE_JOB_VOLUMES_FILE"
                        .to_string(),
                ));
            }
        }
        if let Ok(val) = std::env::var("CITADEL_KUBE_JOB_VOLUMES_FILE") {
            config.kube_job_volumes = Some(
                crate::jobs::executor::job_volumes::load(std::path::Path::new(&val)).map_err(
                    |e| ConfigError::InvalidValue("CITADEL_KUBE_JOB_VOLUMES_FILE".to_string(), e),
                )?,
            );
        }
        if let Ok(val) = std::env::var("CITADEL_KUBE_CALLBACK_BASE_URL") {
            config.kube_callback_base_url = Some(val);
        }
        if let Ok(val) = std::env::var("CITADEL_JOB_IMAGE") {
            config.job_image = val;
        }
        if let Ok(val) = std::env::var("CITADEL_JOB_BINARY") {
            config.job_binary = val;
        }
        if let Ok(val) = std::env::var("CITADEL_JOB_MAX_DURATION_SECS") {
            config.job_max_duration_secs = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_JOB_MAX_DURATION_SECS".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_TRANSFER_PARALLELISM") {
            // Zero is rejected here as in `citadel-job`; it used to pass
            // Citadel and then fail every job at startup.
            config.transfer_parallelism =
                parse_positive_secs("CITADEL_TRANSFER_PARALLELISM", &val)? as usize;
        }
        if let Ok(val) = std::env::var("CITADEL_TRANSFER_CHUNK_SIZE_MB") {
            // Zero is rejected here as in `citadel-job`; it used to pass
            // Citadel and then fail every job at startup.
            config.transfer_chunk_size_mb =
                parse_positive_secs("CITADEL_TRANSFER_CHUNK_SIZE_MB", &val)? as usize;
        }
        if let Ok(val) = std::env::var("CITADEL_JOB_CALLBACK_SECRET_FILE") {
            config.job_callback_secret_file = PathBuf::from(val);
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_OWNERSHIP") {
            config.inbox_ownership =
                parse_inbox_ownership(&val, common::config::testing_mode_from_env())?;
        }
        if let Ok(val) = std::env::var("CITADEL_SERVICE_UID") {
            config.service_uid = parse_service_id("CITADEL_SERVICE_UID", &val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_SERVICE_GID") {
            config.service_gid = parse_service_id("CITADEL_SERVICE_GID", &val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_MKINBOX_PATH") {
            config.mkinbox_path = PathBuf::from(val);
        }
        if let Ok(val) = std::env::var("CITADEL_BARBICAN_API_URL") {
            config.barbican_api_url = val;
        }
        // A typo used to surface only as failed Barbican calls.
        if !common::config::is_http_url(&config.barbican_api_url) {
            return Err(ConfigError::InvalidValue(
                "CITADEL_BARBICAN_API_URL".to_string(),
                format!(
                    "'{}' is not an http(s) URL with a host",
                    config.barbican_api_url
                ),
            ));
        }
        if let Ok(val) = std::env::var("CITADEL_BARBICAN_API_RETRY_MAX") {
            config.barbican_api_retry_max = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_BARBICAN_API_RETRY_MAX".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_BARBICAN_API_RETRY_BACKOFF_MS") {
            config.barbican_api_retry_backoff_ms = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_BARBICAN_API_RETRY_BACKOFF_MS".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_BARBICAN_API_TIMEOUT_SECS") {
            config.barbican_api_timeout_secs = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_BARBICAN_API_TIMEOUT_SECS".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_BARBICAN_BREAKER_THRESHOLD") {
            config.barbican_breaker_threshold =
                parse_positive_secs("CITADEL_BARBICAN_BREAKER_THRESHOLD", &val)?
                    .min(u64::from(u32::MAX)) as u32;
        }
        if let Ok(val) = std::env::var("CITADEL_REQUEST_TIMEOUT_SECS") {
            config.request_timeout_secs =
                parse_positive_secs("CITADEL_REQUEST_TIMEOUT_SECS", &val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_JOB_STATUS_POLL_INTERVAL_SECS") {
            config.job_status_poll_interval_secs = parse_job_status_poll_interval(&val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_JOB_CANCEL_GRACE_SECS") {
            config.job_cancel_grace_secs =
                parse_positive_secs("CITADEL_JOB_CANCEL_GRACE_SECS", &val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_PROGRESS_UPDATE_INTERVAL_SECS") {
            // Zero is rejected here as in `citadel-job`; it used to pass
            // Citadel and then fail every job at startup.
            config.progress_update_interval_secs =
                parse_positive_secs("CITADEL_PROGRESS_UPDATE_INTERVAL_SECS", &val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_QUEUE_PUBLISH_RATE_LIMIT") {
            config.queue_publish_rate_limit = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_QUEUE_PUBLISH_RATE_LIMIT".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_QUEUE_DELETE_RATE_LIMIT") {
            config.queue_delete_rate_limit = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_QUEUE_DELETE_RATE_LIMIT".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_QUEUE_PUBLISH_CPU_LIMIT") {
            config.queue_publish_cpu_limit = val;
        }
        if let Ok(val) = std::env::var("CITADEL_QUEUE_PUBLISH_MEMORY_LIMIT") {
            config.queue_publish_memory_limit = val;
        }
        if let Ok(val) = std::env::var("CITADEL_QUEUE_DELETE_CPU_LIMIT") {
            config.queue_delete_cpu_limit = val;
        }
        if let Ok(val) = std::env::var("CITADEL_QUEUE_DELETE_MEMORY_LIMIT") {
            config.queue_delete_memory_limit = val;
        }
        if let Ok(val) = std::env::var("CITADEL_CATALOG_NOTIFY_RETRY_MAX") {
            config.catalog_notify_retry_max = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_CATALOG_NOTIFY_RETRY_MAX".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_CATALOG_NOTIFY_RETRY_BACKOFF_MS") {
            config.catalog_notify_retry_backoff_ms = val.parse().map_err(|_| {
                ConfigError::InvalidValue(
                    "CITADEL_CATALOG_NOTIFY_RETRY_BACKOFF_MS".to_string(),
                    val,
                )
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_CATALOG_NOTIFY_TIMEOUT_SECS") {
            config.catalog_notify_timeout_secs = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_CATALOG_NOTIFY_TIMEOUT_SECS".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_LTA_NOTIFY_RETRY_MAX") {
            config.lta_notify_retry_max = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_LTA_NOTIFY_RETRY_MAX".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_LTA_NOTIFY_RETRY_BACKOFF_MS") {
            config.lta_notify_retry_backoff_ms = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_LTA_NOTIFY_RETRY_BACKOFF_MS".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_LTA_NOTIFY_TIMEOUT_SECS") {
            config.lta_notify_timeout_secs = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_LTA_NOTIFY_TIMEOUT_SECS".to_string(), val)
            })?;
        }

        // Inbox security settings
        if std::env::var_os("CITADEL_INBOX_ALLOW_EXTERNAL_SYMLINKS").is_some() {
            return Err(ConfigError::InvalidValue(
                "CITADEL_INBOX_ALLOW_EXTERNAL_SYMLINKS".to_string(),
                "is no longer supported: external symlinks are allowed only into the roots \
                 of CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS or the link sources of \
                 CITADEL_KUBE_JOB_VOLUMES_FILE"
                    .to_string(),
            ));
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS") {
            config.inbox.external_symlink_roots = parse_external_roots(&val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_MAX_RECURSION_DEPTH") {
            config.inbox.max_recursion_depth = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_INBOX_MAX_RECURSION_DEPTH".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_MAX_ERRORS_BEFORE_FAIL") {
            config.inbox.max_errors_before_fail = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_INBOX_MAX_ERRORS_BEFORE_FAIL".to_string(), val)
            })?;
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_MAX_PATH_LENGTH") {
            let len: usize = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_INBOX_MAX_PATH_LENGTH".to_string(), val)
            })?;
            config.inbox.max_path_length = if len == 0 { None } else { Some(len) };
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_MAX_TOTAL_FILES") {
            let count: u64 = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_INBOX_MAX_TOTAL_FILES".to_string(), val)
            })?;
            config.inbox.max_total_files = if count == 0 { None } else { Some(count) };
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_MAX_TOTAL_SYMLINKS") {
            let count: u32 = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_INBOX_MAX_TOTAL_SYMLINKS".to_string(), val)
            })?;
            config.inbox.max_total_symlinks = if count == 0 { None } else { Some(count) };
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_MAX_SYMLINK_DEPTH") {
            let depth: u32 = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_INBOX_MAX_SYMLINK_DEPTH".to_string(), val)
            })?;
            config.inbox.max_symlink_depth = if depth == 0 { None } else { Some(depth) };
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_MAX_SYMLINK_REFERENCES") {
            let refs: u32 = val.parse().map_err(|_| {
                ConfigError::InvalidValue("CITADEL_INBOX_MAX_SYMLINK_REFERENCES".to_string(), val)
            })?;
            config.inbox.max_symlink_references = if refs == 0 { None } else { Some(refs) };
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_ATOMIC_TRANSFER") {
            config.inbox.atomic_transfer = parse_bool(&val)?;
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN") {
            config.inbox.pre_transfer_integrity_scan = parse_bool(&val)?;
        }
        for (var, slot) in [
            ("CITADEL_OWNER_MIN_ID", &mut config.owner_ids.min),
            ("CITADEL_OWNER_MAX_ID", &mut config.owner_ids.max),
        ] {
            if let Ok(val) = std::env::var(var) {
                *slot = val
                    .trim()
                    .parse()
                    .map_err(|_| ConfigError::InvalidValue(var.to_string(), val))?;
            }
        }
        common::ids::IdRange::new(config.owner_ids.min, config.owner_ids.max).map_err(|e| {
            ConfigError::InvalidValue("CITADEL_OWNER_MIN_ID / CITADEL_OWNER_MAX_ID".to_string(), e)
        })?;
        if let Ok(val) = std::env::var("CITADEL_INBOX_MAX_TOTAL_BYTES") {
            config.inbox.max_total_bytes = Some(parse_max_total_bytes(&val)?);
        }
        if let Ok(val) = std::env::var("CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT") {
            config.inbox.declared_size_tolerance_percent = val.trim().parse().map_err(|_| {
                ConfigError::InvalidValue(
                    "CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT".to_string(),
                    val,
                )
            })?;
        }

        // With a volumes file, the link sources are the roots and its
        // destinations the destinations (one source of truth); job pods get
        // paths, not the file.
        if let Some(volumes) = &config.kube_job_volumes {
            if std::env::var_os("CITADEL_DESTINATIONS").is_some() {
                return Err(ConfigError::InvalidValue(
                    "CITADEL_DESTINATIONS".to_string(),
                    "must not be set together with CITADEL_KUBE_JOB_VOLUMES_FILE \
                     (its destinations are used)"
                        .to_string(),
                ));
            }
            if volumes.inbox.path != config.inbox_base_path {
                return Err(ConfigError::InvalidValue(
                    "CITADEL_KUBE_JOB_VOLUMES_FILE".to_string(),
                    format!(
                        "inbox.path {:?} must equal CITADEL_INBOX_BASE_PATH {:?}",
                        volumes.inbox.path, config.inbox_base_path
                    ),
                ));
            }
            config.destinations = volumes.destination_paths();
            if !config.inbox.external_symlink_roots.is_empty() {
                return Err(ConfigError::InvalidValue(
                    "CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS".to_string(),
                    "must not be set together with CITADEL_KUBE_JOB_VOLUMES_FILE \
                     (the link sources there are the roots)"
                        .to_string(),
                ));
            }
            config.inbox.external_symlink_roots = volumes.link_roots();
        }
        config.validate_destinations()?;
        config.validate_external_roots()?;
        config.validate_request_timeout()?;
        // `validate_job_storage` is NOT called here: `citadel-job` pods also
        // load this config and do not set the executor variables. The
        // service calls it at startup (main.rs).
        Ok(config)
    }

    /// Worst-case seconds for one call to Barbican: every attempt times out
    /// (`retry_max + 1` attempts) plus the backoff between them (doubling
    /// from `barbican_api_retry_backoff_ms`, capped at 30 s), rounded up.
    pub fn barbican_call_budget_secs(&self) -> u64 {
        let attempts = u64::from(self.barbican_api_retry_max) + 1;
        let mut backoff_ms = self.barbican_api_retry_backoff_ms;
        let mut total_backoff_ms = 0u64;
        for _ in 0..self.barbican_api_retry_max {
            total_backoff_ms = total_backoff_ms.saturating_add(backoff_ms);
            backoff_ms = backoff_ms.saturating_mul(2).min(30_000);
        }
        attempts
            .saturating_mul(self.barbican_api_timeout_secs)
            .saturating_add(total_backoff_ms.div_ceil(1000))
    }

    /// `request_timeout_secs` must exceed `barbican_call_budget_secs`: the
    /// trigger routes wait for Barbican, and the old fixed 10 s cut them off
    /// while the operation still started.
    pub fn validate_request_timeout(&self) -> Result<(), ConfigError> {
        let budget = self.barbican_call_budget_secs();
        if self.request_timeout_secs <= budget {
            return Err(ConfigError::InvalidValue(
                "CITADEL_REQUEST_TIMEOUT_SECS".to_string(),
                format!(
                    "{} must exceed the worst case of a Barbican call ({}s = (RETRY_MAX+1) x \
                     TIMEOUT_SECS + backoff)",
                    self.request_timeout_secs, budget
                ),
            ));
        }
        Ok(())
    }

    /// With the Kubernetes executor, job pods mount the shared storage at
    /// Citadel's own base paths, so the job volumes file
    /// (`CITADEL_KUBE_JOB_VOLUMES_FILE`) is required and both base paths
    /// must be absolute (a pod mount path cannot
    /// be relative). Called by the service at startup (not by `from_env`,
    /// which job pods also use), so a mistake fails the deploy, not the
    /// first job.
    pub fn validate_job_storage(&self) -> Result<(), ConfigError> {
        if self.job_executor != JobExecutorType::Kubernetes {
            return Ok(());
        }
        if self.kube_job_volumes.is_none() {
            return Err(ConfigError::InvalidValue(
                "CITADEL_KUBE_JOB_VOLUMES_FILE".to_string(),
                "must name the job volumes file (volume catalog, inbox, destinations, link sources) when \
                 CITADEL_JOB_EXECUTOR=kubernetes"
                    .to_string(),
            ));
        }
        match self.kube_callback_base_url.as_deref() {
            Some(url) if common::config::is_http_url(url) => {}
            other => {
                return Err(ConfigError::InvalidValue(
                    "CITADEL_KUBE_CALLBACK_BASE_URL".to_string(),
                    format!(
                        "must be the http(s) URL job pods use to reach Citadel when \
                         CITADEL_JOB_EXECUTOR=kubernetes, got {:?}",
                        other.unwrap_or("")
                    ),
                ));
            }
        }
        // Kubernetes reruns pods the cluster stopped; only the atomic
        // transfer (temp dir + commit marker + rename) is safe to rerun.
        if !self.inbox.atomic_transfer {
            return Err(ConfigError::InvalidValue(
                "CITADEL_INBOX_ATOMIC_TRANSFER".to_string(),
                "must be true when CITADEL_JOB_EXECUTOR=kubernetes (interrupted jobs \
                 are rerun, which only the atomic transfer handles safely)"
                    .to_string(),
            ));
        }
        for (var, path) in [("CITADEL_INBOX_BASE_PATH", &self.inbox_base_path)] {
            if !path.is_absolute() {
                return Err(ConfigError::InvalidValue(
                    var.to_string(),
                    format!(
                        "'{}' must be absolute when CITADEL_JOB_EXECUTOR=kubernetes \
                         (job pods mount the shared volume at this path)",
                        path.display()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// With ownership enforced, the create path needs the setuid helper and
    /// its root-owned configuration for this inbox base
    /// (`storage::mkinbox::check_installation`). Called by the service at
    /// startup (main.rs), so a broken image or deployment fails the deploy,
    /// not every create.
    /// Destinations: at least one; valid names; paths that do not overlap
    /// each other or the inbox base (a publish must never write into
    /// another destination or an inbox). Lexical; absolute paths are
    /// required with the Kubernetes executor (checked in the volumes file).
    pub fn validate_destinations(&self) -> Result<(), ConfigError> {
        let invalid =
            |why: String| ConfigError::InvalidValue("CITADEL_DESTINATIONS".to_string(), why);
        if self.destinations.is_empty() {
            return Err(invalid("must name at least one destination".to_string()));
        }
        let overlaps =
            |a: &std::path::Path, b: &std::path::Path| a.starts_with(b) || b.starts_with(a);
        let entries: Vec<_> = self.destinations.iter().collect();
        for (i, (name, path)) in entries.iter().enumerate() {
            common::warehouse::check_destination_name(name).map_err(invalid)?;
            if path.as_os_str().is_empty() {
                return Err(invalid(format!("destination '{name}' has no path")));
            }
            if overlaps(path, &self.inbox_base_path) {
                return Err(invalid(format!(
                    "destination '{name}' ({path:?}) overlaps CITADEL_INBOX_BASE_PATH"
                )));
            }
            for (other, other_path) in &entries[i + 1..] {
                if overlaps(path, other_path) {
                    return Err(invalid(format!(
                        "destinations '{name}' and '{other}' overlap"
                    )));
                }
            }
        }
        Ok(())
    }

    /// External-symlink roots must not equal, contain or lie inside the
    /// inbox base (other users' inboxes), the warehouse, or Citadel's own
    /// paths in job pods ([`RESERVED_JOB_PATHS`]): a symlink could otherwise
    /// publish their content. A lexical check; the transfer re-checks the
    /// canonical target.
    pub fn validate_external_roots(&self) -> Result<(), ConfigError> {
        let overlaps =
            |a: &std::path::Path, b: &std::path::Path| a.starts_with(b) || b.starts_with(a);
        let reserved: Vec<(String, PathBuf)> = [
            // Destinations are not reserved: an operator may list one as a
            // link source (decision 28); in-progress entries are refused by
            // the transfer's `.citadel-` rule.
            (
                "CITADEL_INBOX_BASE_PATH".to_string(),
                self.inbox_base_path.clone(),
            ),
        ]
        .into_iter()
        .chain(
            RESERVED_JOB_PATHS
                .iter()
                .map(|p| (p.to_string(), PathBuf::from(p))),
        )
        .collect();
        for root in &self.inbox.external_symlink_roots {
            check_plain_absolute(root).map_err(|e| {
                ConfigError::InvalidValue("CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS".to_string(), e)
            })?;
            for (what, path) in &reserved {
                if overlaps(root, path) {
                    return Err(ConfigError::InvalidValue(
                        "CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS".to_string(),
                        format!("root {root:?} overlaps {what} ({path:?})"),
                    ));
                }
            }
        }
        Ok(())
    }

    /// URLs the Citadel service calls must use `https` outside testing mode
    /// (`common::config::check_service_url`): `CITADEL_BARBICAN_API_URL`
    /// (service tokens travel on it) and, with the Kubernetes executor,
    /// `CITADEL_KUBE_CALLBACK_BASE_URL` (job pods reach Citadel through the
    /// TLS gateway). Service only: job pods load this config too, without
    /// these variables.
    pub fn validate_service_urls(&self, testing_mode: bool) -> Result<(), ConfigError> {
        let check = |var: &str, url: &str| {
            common::config::check_service_url(var, url, testing_mode)
                .map_err(|e| ConfigError::InvalidValue(var.to_string(), e))
        };
        check("CITADEL_BARBICAN_API_URL", &self.barbican_api_url)?;
        if self.job_executor == JobExecutorType::Kubernetes
            && let Some(url) = &self.kube_callback_base_url
        {
            check("CITADEL_KUBE_CALLBACK_BASE_URL", url)?;
        }
        Ok(())
    }

    /// Production mode requires a global byte cap
    /// (`CITADEL_INBOX_MAX_TOTAL_BYTES`): without it one inbox could fill
    /// the warehouse filesystem. Testing mode may leave it unset
    /// (unlimited). Service only, like the other `validate_*` checks.
    pub fn validate_byte_cap(&self, testing_mode: bool) -> Result<(), ConfigError> {
        if self.inbox.max_total_bytes.is_none() && !testing_mode {
            return Err(ConfigError::InvalidValue(
                "CITADEL_INBOX_MAX_TOTAL_BYTES".to_string(),
                format!(
                    "must be set in production mode (the most bytes one publish may write; \
                     unset is allowed only with {})",
                    common::config::TESTING_MODE_VAR
                ),
            ));
        }
        Ok(())
    }

    pub fn validate_inbox_ownership(&self) -> Result<(), ConfigError> {
        if self.inbox_ownership != InboxOwnership::Enforce {
            return Ok(());
        }
        crate::storage::mkinbox::check_installation(
            &self.mkinbox_path,
            std::path::Path::new(crate::storage::mkinbox::CONFIG_PATH),
            &self.inbox_base_path,
        )
        .map_err(|reason| ConfigError::InvalidValue("CITADEL_MKINBOX_PATH".to_string(), reason))
    }

    /// Environment variables that carry the warehouse base path and inbox
    /// security settings to job executors (citadel-job).
    ///
    /// Executors should forward these to spawned jobs so that the transfer
    /// runs against the same protected base and security limits as the
    /// Citadel service itself.
    pub fn inbox_env_vars(&self) -> Vec<(String, String)> {
        let inbox = &self.inbox;
        let mut vars = Vec::new();
        // `off` is only accepted in testing mode, so a job told `off` must
        // run in testing mode too, or its own config load would reject it.
        if self.inbox_ownership == InboxOwnership::Off {
            vars.push((
                common::config::TESTING_MODE_VAR.to_string(),
                "1".to_string(),
            ));
        }
        // CITADEL_PROTECTED_BASE_PATH is per job (its destination), set by
        // `executor::job_path_env`.
        vars.extend([
            (
                "CITADEL_INBOX_OWNERSHIP".to_string(),
                self.inbox_ownership.as_str().to_string(),
            ),
            (
                "CITADEL_SERVICE_UID".to_string(),
                self.service_uid.to_string(),
            ),
            (
                "CITADEL_SERVICE_GID".to_string(),
                self.service_gid.to_string(),
            ),
            (
                "CITADEL_OWNER_MIN_ID".to_string(),
                self.owner_ids.min.to_string(),
            ),
            (
                "CITADEL_OWNER_MAX_ID".to_string(),
                self.owner_ids.max.to_string(),
            ),
            (
                "CITADEL_INBOX_MAX_RECURSION_DEPTH".to_string(),
                inbox.max_recursion_depth.to_string(),
            ),
            (
                "CITADEL_INBOX_MAX_ERRORS_BEFORE_FAIL".to_string(),
                inbox.max_errors_before_fail.to_string(),
            ),
            (
                "CITADEL_INBOX_MAX_PATH_LENGTH".to_string(),
                inbox
                    .max_path_length
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "0".to_string()),
            ),
            (
                "CITADEL_INBOX_MAX_TOTAL_FILES".to_string(),
                inbox
                    .max_total_files
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "0".to_string()),
            ),
            (
                "CITADEL_INBOX_MAX_TOTAL_SYMLINKS".to_string(),
                inbox
                    .max_total_symlinks
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "0".to_string()),
            ),
            (
                "CITADEL_INBOX_MAX_SYMLINK_DEPTH".to_string(),
                inbox
                    .max_symlink_depth
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "0".to_string()),
            ),
            (
                "CITADEL_INBOX_MAX_SYMLINK_REFERENCES".to_string(),
                inbox
                    .max_symlink_references
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "0".to_string()),
            ),
            (
                "CITADEL_INBOX_ATOMIC_TRANSFER".to_string(),
                inbox.atomic_transfer.to_string(),
            ),
            (
                "CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN".to_string(),
                inbox.pre_transfer_integrity_scan.to_string(),
            ),
            (
                "CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT".to_string(),
                inbox.declared_size_tolerance_percent.to_string(),
            ),
        ]);
        if !inbox.external_symlink_roots.is_empty() {
            let roots: Vec<String> = inbox
                .external_symlink_roots
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            vars.push((
                "CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS".to_string(),
                roots.join(","),
            ));
        }
        if let Some(max) = inbox.max_total_bytes {
            vars.push(("CITADEL_INBOX_MAX_TOTAL_BYTES".to_string(), max.to_string()));
        }
        vars
    }
}

fn parse_bool(val: &str) -> Result<bool, ConfigError> {
    match val.to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::InvalidValue(
            "boolean".to_string(),
            val.to_string(),
        )),
    }
}

/// Parse `CITADEL_MONGODB_INBOX_COLLECTION`: a non-blank collection name.
pub(crate) fn parse_inbox_collection(val: &str) -> Result<String, ConfigError> {
    if val.trim().is_empty() {
        return Err(ConfigError::InvalidValue(
            "CITADEL_MONGODB_INBOX_COLLECTION".to_string(),
            val.to_string(),
        ));
    }
    Ok(val.to_string())
}

/// Parse `CITADEL_JOB_EXECUTOR`: `kubernetes` or `mock` (any case). Anything
/// else used to mean Kubernetes silently.
pub(crate) fn parse_job_executor(val: &str) -> Result<JobExecutorType, ConfigError> {
    match val.trim().to_ascii_lowercase().as_str() {
        "kubernetes" => Ok(JobExecutorType::Kubernetes),
        "mock" => Ok(JobExecutorType::Mock),
        _ => Err(ConfigError::InvalidValue(
            "CITADEL_JOB_EXECUTOR".to_string(),
            format!("'{val}' (expected 'kubernetes' or 'mock')"),
        )),
    }
}

/// Parse a duration in whole seconds that must be at least 1.
pub(crate) fn parse_positive_secs(var: &str, val: &str) -> Result<u64, ConfigError> {
    match val.trim().parse::<u64>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(ConfigError::InvalidValue(var.to_string(), val.to_string())),
    }
}

/// Parse `CITADEL_JOB_STATUS_POLL_INTERVAL_SECS`: a positive integer (a zero
/// interval would make `tokio::time::interval` panic).
pub(crate) fn parse_job_status_poll_interval(val: &str) -> Result<u64, ConfigError> {
    match val.trim().parse::<u64>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(ConfigError::InvalidValue(
            "CITADEL_JOB_STATUS_POLL_INTERVAL_SECS".to_string(),
            val.to_string(),
        )),
    }
}
