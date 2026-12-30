# Development Guide

How to run, test and extend Barbican. Setup, build commands, code style, common
problems, the container image and the contribution process are the same for
every crate: see the [Workspace Development Guide](../../../common/src/docs/development.md).

## Table of Contents

- [Running Locally](#running-locally)
- [Testing](#testing)
- [Adding New Features](#adding-new-features)
- [Debugging](#debugging)
- [Deployment](#deployment)

---

## Running Locally

### Environment Setup

Create a `.env` file in the project root:

```bash
# .env file
BARBICAN_BIND_ADDRESS=127.0.0.1:8080
BARBICAN_MONGODB_URI=mongodb://localhost:27017
BARBICAN_MONGODB_DATABASE=data_warehouse_dev
BARBICAN_KEYCLOAK_URL=http://localhost:8080
BARBICAN_KEYCLOAK_REALM=data-warehouse
BARBICAN_KEYCLOAK_CLIENT_ID=barbican-dev
BARBICAN_CITADEL_API_URL=http://localhost:8081
BARBICAN_PROMETHEUS_PORT=9091
RUST_LOG=debug
# Testing mode: allows a localhost Keycloak default and a static/missing
# Citadel service token. Services are in production mode without it.
CI_TESTING=1
```

Auth variables (`BARBICAN_KEYCLOAK_*`, `BARBICAN_ALLOWED_ALGORITHMS`, ...) are
read by `common::AuthConfig::from_env_prefixed("BARBICAN")`; an invalid value
stops startup before MongoDB is contacted. There is no client secret
variable. See [Configuration](configuration.md).

### Run with Cargo

```bash
# Load environment and run
source .env && cargo run --package barbican

# Or use direnv for automatic loading
direnv allow
cargo run --package barbican
```

### Run with Docker

Build the [image](../../../common/src/docs/development.md#container-image), then:

```bash
docker run -p 8080:8080 -p 9091:9091 --env-file .env data-warehouse-ingest:dev barbican
```

---

## Testing

### Test Structure

```
barbican/src/
├── tests/              # Integration tests
│   ├── mod.rs
│   ├── main_tests.rs
│   ├── metrics_tests.rs
│   ├── integration_tests.rs
│   ├── config_tests.rs          # Config::from_lookup defaults/overrides/errors
│   ├── citadel_client_tests.rs  # CitadelClient Bearer token + 401 refresh
│   └── handlers/
│       ├── create_inbox_tests.rs
│       ├── get_inbox_tests.rs
│       ├── ready_tests.rs
│       └── ...
└── test_utils/         # Test utilities (cfg(test))
    └── mod.rs          # create_test_state, test_auth_state
```

### Running Tests

```bash
cargo test --package barbican                                # no MongoDB needed
cargo test --package barbican --features integration-tests   # needs MongoDB
```

Other options, and the tests of both services together, are in
[common: Running Tests](../../../common/src/docs/development.md#running-tests).

### Test Utilities

`crate::test_utils` is `#[cfg(test)]` (in-crate tests only). It re-exports
`common::test_utils::*` and `common::MockInboxStore`, and adds:

- `create_test_state(store: Arc<MockInboxStore>) -> Arc<AppState>` — default
  `Config`, no Citadel client, `test_auth_state()`, fresh metrics.
- `test_auth_state() -> Arc<common::AuthMiddlewareState>` — built with
  `common::build_auth_state` from a literal `AuthConfig` (unreachable
  localhost Keycloak, roles `read`/`write`); no environment variables read.
- `citadel_stub` — a stub Citadel for handler tests (publish and delete wait
  for Citadel, so they need something on the other end):
  - `start_stub_citadel(status, body)` answers every trigger with a fixed
    status/body and records the requests;
  - `job_started_body(op, job_id)` / `error_body(code, message)` build
    Citadel's real response shapes (`common::api`);
  - `create_test_state_with_citadel(store, url)` is `create_test_state` with
    a Citadel client pointed at the stub;
  - `unreachable_url()` gives a URL that refuses connections.

**Mock Store:**
```rust
use crate::test_utils::create_test_state;
use common::MockInboxStore;
use common::test_utils::create_test_inbox_with_id;

#[tokio::test]
async fn test_handler_with_mock() {
    let inbox_id = ObjectId::new();
    let inbox = create_test_inbox_with_id(inbox_id, "test-inbox", 100);

    let mut mock_store = MockInboxStore::new();
    mock_store
        .expect_find_one()
        .returning(move |_| Ok(Some(inbox.clone())));

    let state = create_test_state(Arc::new(mock_store));
    let app = Router::new()
        .route("/api/v1/inbox/{id}", get(get_inbox))
        .with_state(state);

    // Drive `app` with tower::ServiceExt::oneshot
}
```

**Production wiring** (outside tests), for reference:
```rust
let auth_state = common::build_auth_state(&auth_config, "barbican");
// Option<ServiceTokenSource> from ServiceTokenSource::from_env("BARBICAN", "CITADEL", &auth_config)
let citadel_token = citadel_token.map(|s| Arc::new(ServiceTokenProvider::new(s)));
let state = Arc::new(AppState::new(store, config, auth_state, citadel_token));
```

**Config in tests:** `Config::default()` reads no environment variables, so
it is safe in parallel tests. To test env parsing, call
`Config::from_lookup` with a map instead of mutating the process environment
(see `src/tests/config_tests.rs`).

**Citadel client tests** (`src/tests/citadel_client_tests.rs`): a stub
Citadel (axum on `127.0.0.1:0`) records the `Authorization` header and can
reject the first N requests with 401; tokens come from the
[mock Keycloak](../../../common/src/docs/testing.md#signed-test-tokens-and-mock-keycloak). They
cover: Bearer token sent, a single 401 triggers one refresh and retry, a
persistent 401 returns an error.

**Fixtures and builders** come from `common::test_utils`:
[common: Testing](../../../common/src/docs/testing.md#builders).

### Writing Tests

**Unit Test Example:**
```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::create_test_state;
    
    #[test]
    fn test_validate_inbox_name() {
        assert!(validate_name("valid-name").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("name with spaces").is_err());
    }
    
    #[tokio::test]
    async fn test_create_inbox_handler() {
        let mock_store = MockInboxStore::new();
        let state = create_test_state(Arc::new(mock_store));
        
        let request = CreateInboxRequest {
            name: "test-inbox".to_string(),
            size: 1024,
            warehouse_path: "/data/test".to_string(),
            ..Default::default()
        };
        
        let response = create_inbox(State(state), Json(request)).await;
        
        assert!(response.is_ok());
    }
}
```

---

## Adding New Features

### New Endpoint Example

**Step 1: Create Handler** (`src/handlers/my_feature.rs`):
```rust
use axum::{
    extract::{Json, Path, State},
    http::StatusCode,
};
use std::sync::Arc;
use crate::AppState;
use common::{AppError, AppJson, InboxDB};
use mongodb::bson::doc;

#[derive(Debug, serde::Deserialize)]
pub struct MyFeatureRequest {
    pub data: String,
}

pub async fn my_feature_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<ObjectId>,
    Json(input): Json<MyFeatureRequest>,
) -> Result<AppJson<InboxDB>, AppError> {
    // Validate input
    if input.data.is_empty() {
        return Err(AppError::ValidationError("Data cannot be empty".to_string()));
    }
    
    // Find inbox
    let mut inbox = state.store
        .find_one(doc! { "_id": id })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?
        .ok_or_else(|| AppError::InboxNotFound(id.to_string()))?;
    
    // Perform operation
    inbox.updated_at = chrono::Utc::now();
    
    // Update database
    state.store
        .update_one(doc! { "_id": id }, doc! { "$set": { "updated_at": inbox.updated_at } })
        .await?;
    
    Ok(AppJson::new(inbox))
}
```

**Step 2: Export Handler** (`src/handlers/mod.rs`):
```rust
pub mod my_feature;
pub use my_feature::my_feature_handler;
```

**Step 3: Add Route** (`create_app` in `src/lib.rs`): add it to the group whose
roles it needs (`read_routes`, `write_routes` or `internal_routes`). The group's
auth layer checks the role; handlers do not.
```rust
let write_routes = Router::new()
    // ... existing routes ...
    .route("/api/v1/inbox/{id}/my-feature", post(handlers::my_feature_handler))
    .layer(auth(roles::WRITERS));
```

**Step 4: Write Tests** (`src/tests/handlers/my_feature.rs`):
```rust
#[tokio::test]
async fn test_my_feature_handler() {
    let mock_store = MockInboxStore::new();
    // ... setup mocks ...
    
    let response = my_feature_handler(State(state), Path(id), Json(request)).await;
    
    assert!(response.is_ok());
}
```

**Step 5: Update Documentation**:
- Add to `docs/api-reference.md`
- Update `docs/architecture.md` if needed
- Add to `README.md` table of contents

---

## Debugging

Log filters, tracing spans and common problems:
[common: Debugging](../../../common/src/docs/development.md#debugging).

### Debugging with IDE

**VS Code with rust-analyzer:**
1. Install rust-analyzer extension
2. Create `.vscode/launch.json`:
   ```json
   {
       "version": "0.2.0",
       "configurations": [
           {
               "type": "lldb",
               "request": "launch",
               "name": "Debug Barbican",
               "cargo": {
                   "args": ["build", "--package=barbican", "--bin=barbican"],
                   "filter": {
                       "kind": "bin"
                   }
               },
               "env": {
                   "RUST_LOG": "debug"
               }
           }
       ]
   }
   ```

---

## Deployment

The image is described in [common: Container Image](../../../common/src/docs/development.md#container-image).

### Kubernetes Deployment

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: barbican
spec:
  replicas: 3
  selector:
    matchLabels:
      app: barbican
  template:
    metadata:
      labels:
        app: barbican
    spec:
      containers:
      - name: barbican
        image: barbican:latest
        ports:
        - containerPort: 8080
        - containerPort: 9091
          name: metrics
        env:
        - name: BARBICAN_MONGODB_URI
          valueFrom:
            secretKeyRef:
              name: barbican-secrets
              key: mongodb-uri
        readinessProbe:
          httpGet:
            path: /ready
            port: 8080
          initialDelaySeconds: 5
          periodSeconds: 10
        livenessProbe:
          httpGet:
            path: /health
            port: 8080
          initialDelaySeconds: 15
          periodSeconds: 20
```

### Health Checks

```bash
# Health endpoint (no auth required)
curl http://localhost:8080/health

# Readiness endpoint (pings MongoDB):
#   200 {"status":"ready","mongodb":"connected"}
#   503 {"status":"not_ready","mongodb":"disconnected"}
curl http://localhost:8080/ready

# Metrics endpoint
curl http://localhost:9091/metrics
```

---

*See also:*
- [Workspace Development Guide](../../../common/src/docs/development.md) - Setup, build, style, contributing
- [Architecture](architecture.md) - System design
- [API Reference](api-reference.md) - Endpoint documentation
- [Configuration](configuration.md) - Environment variables
