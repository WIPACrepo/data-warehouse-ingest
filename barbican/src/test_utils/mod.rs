pub use common::test_utils::*;

#[cfg(test)]
pub mod citadel_stub;

#[cfg(test)]
pub use common::MockInboxStore;

use crate::{AppState, Config};
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
pub fn create_test_state(store: Arc<MockInboxStore>) -> Arc<AppState> {
    let config = Config::default();

    let auth_state = crate::test_utils::test_auth_state();

    let metrics = Arc::new(crate::metrics::BarbicanMetrics::new().unwrap());

    Arc::new(AppState {
        store,
        citadel_client: None,
        config,
        auth_state,
        metrics,
    })
}

/// Auth middleware state for tests: a validator pointed at an unreachable
/// localhost Keycloak and the default external roles (`read`, `write`).
#[cfg(test)]
pub fn test_auth_state() -> Arc<common::AuthMiddlewareState> {
    let auth_config = common::AuthConfig {
        keycloak_url: "http://localhost:8080".to_string(),
        keycloak_realm: "test".to_string(),
        keycloak_client_id: "test-client".to_string(),
        required_roles: vec!["read".to_string(), "write".to_string()],
        allowed_algorithms: vec!["RS256".to_string()].into_iter().collect(),
        jwks_refresh_secs: 60,
        jwks_max_stale_secs: 86_400,
        leeway_ms: 5000,
    };
    common::build_auth_state(&auth_config, "barbican")
}

/// Claims for a `write` user named `username` with POSIX ids `id` (in the
/// default `uidNumber`/`gidNumber` claims).
#[cfg(test)]
pub fn user_claims(username: &str, id: u32, roles: &[&str]) -> common::Claims {
    let mut resource_access = std::collections::HashMap::new();
    resource_access.insert(
        "barbican".to_string(),
        common::auth::ResourceAccess {
            roles: roles.iter().map(|r| r.to_string()).collect(),
        },
    );
    let mut extra = std::collections::HashMap::new();
    extra.insert("uidNumber".to_string(), serde_json::json!(id));
    extra.insert("gidNumber".to_string(), serde_json::json!(id));
    common::Claims {
        sub: format!("sub-{username}"),
        iss: "test".to_string(),
        aud: vec!["barbican".to_string()],
        exp: usize::MAX,
        resource_access: Some(resource_access),
        preferred_username: Some(username.to_string()),
        extra,
        ..Default::default()
    }
}

/// Claims of the default test inbox owner (`common::test_utils::test_owner`).
#[cfg(test)]
pub fn owner_claims() -> common::Claims {
    user_claims(TEST_OWNER_USERNAME, TEST_OWNER_ID, &["write"])
}

/// Claims of a `write` user who owns none of the test inboxes.
#[cfg(test)]
pub fn other_user_claims() -> common::Claims {
    user_claims("someone-else", 6000, &["write"])
}

/// Claims of an `admin` (who owns none of the test inboxes).
#[cfg(test)]
pub fn admin_claims() -> common::Claims {
    user_claims("an-admin", 7000, &["admin"])
}
