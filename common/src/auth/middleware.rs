//! Authentication middleware

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

use crate::auth::JwtValidator;
use crate::auth::claims::Claims;
use crate::auth::error::AuthError;
use crate::error::AppError;
use crate::metrics;

/// What [`auth_middleware`] checks: a token valid for `validator`, holding
/// `service_name`'s `admin` role or one of `required_roles`.
///
/// [`build_auth_state`](crate::auth::build_auth_state) returns a base state
/// that admits `admin` only; each route group derives its own with
/// [`requiring`](Self::requiring) and a role set from
/// [`roles`](crate::auth::roles).
#[derive(Clone)]
pub struct AuthMiddlewareState {
    pub validator: Arc<JwtValidator>,
    pub required_roles: Vec<String>,
    pub service_name: String,
}

impl AuthMiddlewareState {
    /// The same validator and service, accepting `roles` (plus `admin`).
    /// An empty slice admits `admin` only.
    pub fn requiring(&self, roles: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            validator: self.validator.clone(),
            required_roles: roles.iter().map(|r| r.to_string()).collect(),
            service_name: self.service_name.clone(),
        })
    }
}

/// Authenticate and authorize a request against the configured JWT validator.
///
/// Rejections return an [`AppError`], which serializes to a JSON body
/// `{error, message}` (decision D7) instead of a bare status code:
/// - missing/invalid `Authorization` header → `AppError::AuthError` (401,
///   code `auth_error`);
/// - JWT validation failure → `AppError::AuthError` (401, redacted reason);
/// - JWKS unavailable/fetch/parse failure → `AppError::ServiceUnavailable`
///   (503, code `service_unavailable`);
/// - missing required role → `AppError::Forbidden` (403, code `forbidden`).
///
/// Authorization is [`is_authorized`]: the service's `admin` role, or any of
/// `required_roles` (set per route group, see [`crate::auth::roles`]). The
/// check fails closed: an empty `required_roles` list admits `admin` only.
/// (It used to disable the role gate entirely, which left Barbican's
/// internal routes open to every token holder.)
pub async fn auth_middleware(
    State(state): State<Arc<AuthMiddlewareState>>,
    mut request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let auth_header = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());

    let token = match auth_header {
        Some(header) if header.starts_with("Bearer ") => &header[7..],
        _ => {
            tracing::warn!("Missing or invalid authorization header");
            return Err(AppError::AuthError(
                "Missing or invalid Authorization header".to_string(),
            ));
        }
    };

    let claims = match state.validator.validate(token).await {
        Ok(claims) => claims,
        Err(e) => {
            tracing::warn!("JWT validation failed: {}", redact_auth_error(&e));
            // One mapping for 401 vs 503 (`AuthError::is_server_side`).
            return Err(if e.is_server_side() {
                AppError::ServiceUnavailable("JWT verification temporarily unavailable".to_string())
            } else {
                AppError::AuthError(redact_auth_error(&e))
            });
        }
    };

    let has_required_role = is_authorized(&claims, &state.service_name, &state.required_roles);

    if !has_required_role {
        // Track which specific role was missing for denied requests
        // Denied, so the caller holds none of these roles (nor admin).
        for role in &state.required_roles {
            metrics::AUTHZ_DENIED_BY_ROLE
                .with_label_values(&[role, &state.service_name])
                .inc();
        }
        tracing::warn!(
            "User [REDACTED] lacks required roles for service '{}'",
            state.service_name
        );
        metrics::AUTHZ_CHECK_TOTAL
            .with_label_values(&["denied", &state.service_name])
            .inc();
        return Err(AppError::Forbidden(format!(
            "Missing required role for service '{}'",
            state.service_name
        )));
    }

    metrics::AUTHZ_CHECK_TOTAL
        .with_label_values(&["allowed", &state.service_name])
        .inc();
    request.extensions_mut().insert(claims);

    Ok(next.run(request).await)
}

/// The role decision made by [`auth_middleware`].
///
/// True when `claims` hold `service`'s `admin` role, or any role in
/// `required_roles` for `service`. Fails closed: an empty `required_roles`
/// admits `admin` only, never "any valid token".
pub fn is_authorized(claims: &Claims, service: &str, required_roles: &[String]) -> bool {
    claims.is_admin(service)
        || required_roles
            .iter()
            .any(|role| claims.has_role(service, role))
}

fn redact_auth_error(err: &AuthError) -> String {
    match err {
        AuthError::InvalidToken(_) => "Invalid token".to_string(),
        AuthError::TokenExpired => "Token expired".to_string(),
        AuthError::InvalidIssuer => "Invalid issuer".to_string(),
        AuthError::InvalidAudience => "Invalid audience".to_string(),
        AuthError::MissingKeyId => "Missing key ID".to_string(),
        AuthError::UnknownKeyId(_) => "Unknown key ID".to_string(),
        AuthError::AlgorithmNotAllowed(_) => "Algorithm not allowed".to_string(),
        _ => "Authentication failed".to_string(),
    }
}

pub trait ClaimsExtractor {
    fn claims(&self) -> Option<&Claims>;
}

impl ClaimsExtractor for Request {
    fn claims(&self) -> Option<&Claims> {
        self.extensions().get::<Claims>()
    }
}
