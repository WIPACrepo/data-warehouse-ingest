//! Authentication for the job-facing routes (`/api/v1/job/callback`,
//! `/api/v1/job/progress`).
//!
//! These routes accept **either** of two credentials:
//!
//! 1. **Bearer JWT with Citadel `admin`** — an operator acting on a job by
//!    hand (e.g. finishing a stuck job). The JWT signature and `exp` are the
//!    replay protection; the handler skips the timestamp/nonce checks.
//! 2. **No `Authorization` header** — the `citadel-job` worker. The request
//!    must carry an [`X-Citadel-Signature`](crate::jobs::job_key::SIGNATURE_HEADER)
//!    made with the key of the job named in the body's `job_id`
//!    ([`crate::jobs::job_key`], architecture decision 25). This middleware
//!    checks it over the exact body bytes; the handler then requires a fresh
//!    `timestamp` and an unused `nonce` (both inside the signed body). A job
//!    can only act for itself: it holds no other job's key, and Citadel's
//!    master secret never leaves Citadel.
//!
//! **No fall-through:** when an `Authorization` header is present it is
//! authoritative. An invalid token (401) or a valid token without `admin`
//! (403) is rejected even if the request also carries a valid signature, so
//! the two credentials never combine.

use axum::{
    body::Body,
    extract::{OriginalUri, Request, State},
    middleware::Next,
    response::Response,
};
use serde::Deserialize;
use tracing::{error, info, warn};

use crate::AppState;
use crate::error::AppError;
use common::AuthError;

/// Service name whose roles are checked (`resource_access.citadel.roles`).
const SERVICE: &str = "citadel";

/// Who is calling a job route; inserted into request extensions by
/// [`job_caller_auth`] and read by the job handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobCaller {
    /// Authenticated operator holding Citadel `admin` (JWT `sub` kept for audit).
    Admin { subject: String },
    /// The `citadel-job` worker of `job_id`: its signature was verified with
    /// that job's key. The handler must still check timestamp and nonce,
    /// and act only on this job.
    Job { job_id: String },
}

/// Largest job-route body accepted (callbacks and progress reports are a
/// few hundred bytes).
pub const MAX_JOB_BODY_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
struct JobIdOnly {
    job_id: String,
}

/// Middleware for the job routes; see the module docs for the rules.
pub async fn job_caller_auth(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let auth_header = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .map(|v| v.to_str().unwrap_or_default().to_string());

    let caller = match auth_header {
        None => {
            let (caller, verified) = verify_job_signature(&state, request).await?;
            request = verified;
            caller
        }
        Some(header) => {
            let token = header.strip_prefix("Bearer ").ok_or_else(|| {
                warn!("Job route: malformed Authorization header");
                AppError::AuthError("Malformed Authorization header".to_string())
            })?;

            let claims = state
                .auth_state
                .validator
                .validate(token)
                .await
                .map_err(|e| match e {
                    AuthError::JwksNotAvailable
                    | AuthError::JwksFetchFailed(_)
                    | AuthError::JwksParseFailed(_) => AppError::ServiceUnavailable(
                        "JWT verification temporarily unavailable".to_string(),
                    ),
                    _ => {
                        warn!("Job route: JWT validation failed");
                        AppError::AuthError("Invalid or expired token".to_string())
                    }
                })?;

            if !claims.is_admin(SERVICE) {
                warn!("Job route: JWT caller lacks citadel admin role");
                return Err(AppError::Forbidden(
                    "Job routes require the citadel 'admin' role when called with a JWT"
                        .to_string(),
                ));
            }

            info!(subject = %claims.sub, "Job route called by admin JWT");
            JobCaller::Admin {
                subject: claims.sub,
            }
        }
    };

    request.extensions_mut().insert(caller);
    Ok(next.run(request).await)
}

/// Check the worker's signature (module docs) and return the caller with
/// the request, its body restored for the handler.
async fn verify_job_signature(
    state: &AppState,
    request: Request,
) -> Result<(JobCaller, Request), AppError> {
    use crate::jobs::job_key::{SIGNATURE_HEADER, derive_job_key, verify_request};

    // Without a master nothing can be verified: closed, whatever is sent.
    let master = state.callback_secret.read().await.clone();
    let Some(master) = master else {
        error!("Job request rejected: no callback secret is loaded");
        state.metrics.callback_errors_total.inc();
        return Err(AppError::ServiceUnavailable(
            "Job callbacks are disabled: Citadel has no callback secret loaded \
             (CITADEL_JOB_CALLBACK_SECRET_FILE). Operators can still use an admin JWT."
                .to_string(),
        ));
    };

    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_JOB_BODY_BYTES)
        .await
        .map_err(|_| AppError::ValidationError("Job request body too large".to_string()))?;
    let reject = |why: &str| {
        warn!("Job route: {why}");
        state.metrics.callback_errors_total.inc();
        AppError::InvalidCallbackSignature
    };

    let Some(signature) = parts
        .headers
        .get(SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok())
    else {
        return Err(reject("missing signature"));
    };
    let Ok(JobIdOnly { job_id }) = serde_json::from_slice::<JobIdOnly>(&bytes) else {
        return Err(reject("no job_id in the body"));
    };
    // The path the client used (this router is nested under `/api/v1`).
    let path = parts
        .extensions
        .get::<OriginalUri>()
        .map(|u| u.path().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string());

    let key = derive_job_key(&master, &job_id);
    if !verify_request(&key, parts.method.as_str(), &path, &bytes, signature) {
        return Err(reject("invalid signature"));
    }
    Ok((
        JobCaller::Job { job_id },
        Request::from_parts(parts, Body::from(bytes)),
    ))
}
