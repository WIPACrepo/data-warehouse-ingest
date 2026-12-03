use std::str::FromStr;

/// Environment variable that switches a service into **testing mode**.
///
/// Services run in production mode by default. Testing mode is on when this
/// variable exists with any non-empty value (`CI_TESTING=1`, `=yes`, ...).
/// It relaxes only what a CI or developer machine cannot provide:
/// - `{P}_KEYCLOAK_URL` may be unset (defaults to `http://localhost:8080`);
/// - service tokens may be missing, or a static token file.
///
/// Every other check applies in both modes.
pub const TESTING_MODE_VAR: &str = "CI_TESTING";

/// True when `CI_TESTING` is set to a non-empty value (see
/// [`TESTING_MODE_VAR`]). Unset or empty means production mode.
pub fn is_testing_mode<F>(lookup: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    lookup(TESTING_MODE_VAR).is_some_and(|v| !v.trim().is_empty())
}

/// [`is_testing_mode`] on the process environment.
pub fn testing_mode_from_env() -> bool {
    is_testing_mode(|name| std::env::var(name).ok())
}

/// True when `value` is an absolute `http`/`https` URL with a host.
pub fn is_http_url(value: &str) -> bool {
    reqwest::Url::parse(value.trim()).ok().is_some_and(|u| {
        matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
    })
}

/// Check a URL a service calls (Keycloak, the other service, the job
/// callback): an `http`/`https` URL with a host, and **`https`** unless
/// `testing` (`CI_TESTING`). Over plain HTTP an on-path attacker could serve
/// their own JWKS (and forge any token), steal client secrets, or replay
/// service tokens. The message names `var`.
pub fn check_service_url(var: &str, value: &str, testing: bool) -> Result<(), String> {
    let Some(url) = reqwest::Url::parse(value.trim()).ok().filter(|u| {
        matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
    }) else {
        return Err(format!(
            "{var} must be an http(s) URL with a host, got '{value}'"
        ));
    };
    if url.scheme() != "https" && !testing {
        return Err(format!(
            "{var} must use https outside testing mode ({TESTING_MODE_VAR}), got '{value}'"
        ));
    }
    Ok(())
}

/// Log the mode a service starts in; testing mode is a warning, since its
/// relaxations must never reach a real deployment.
pub fn log_run_mode(service: &str) {
    if testing_mode_from_env() {
        tracing::warn!(
            "{service} is running in TESTING mode ({TESTING_MODE_VAR} is set): a missing \
             Keycloak URL and missing/static service tokens are allowed. Never set \
             {TESTING_MODE_VAR} in production."
        );
    } else {
        info!("{service} is running in production mode");
    }
}
use tokio::signal;
use tracing::{Level, error, info};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Set up logging for the application
pub fn logging_setup(crate_name: &str) {
    let mut validation_errors = Vec::new();

    // Define the parsing logic
    let mut get_level = |key: &str, default: &str| {
        let raw = std::env::var(key).unwrap_or_default();
        if raw.is_empty() {
            return default.to_string();
        }
        match Level::from_str(&raw.to_lowercase()) {
            Ok(level) => level.to_string(),
            Err(_) => {
                validation_errors.push(format!(
                    "Invalid log level '{}' for {}; falling back to '{}'",
                    raw, key, default
                ));
                default.to_string()
            }
        }
    };

    // Capture the resolved levels so we can log them later
    let overall = get_level("THIRD_PARTY_LOG_LEVEL", "warn");
    let http = get_level("HTTP_LOG_LEVEL", "debug");
    let crate_level = get_level("LOG_LEVEL", "info");
    let common_crate_name = env!("CARGO_CRATE_NAME");

    let filter_str = format!(
        "{},tower_http={},{}={},{}={}",
        overall, http, common_crate_name, crate_level, crate_name, crate_level
    );

    // Initialize
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| filter_str.clone().into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Log the outcome
    for err in validation_errors {
        error!("{}", err);
    }

    info!("Logging initialized: global={}", filter_str);
}

/// Set up shutdown signal handler for graceful shutdown
pub async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("Shutting down");
}
