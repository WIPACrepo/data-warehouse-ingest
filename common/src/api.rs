//! Cross-service wire types (Barbican ↔ Citadel).
//!
//! **Rule:** every JSON body that crosses the Barbican↔Citadel boundary is
//! defined here, once, and used by both the sender and the receiver. A shape
//! mismatch between the two services then fails to compile instead of failing
//! to parse at runtime (Barbican expected
//! `{job_id, message}` from Citadel, which never sent `message`).
//!
//! The module needs only `serde`, so it has no feature gate.
//!
//! Field attributes (`#[serde(default)]`) are part of the wire contract. The
//! round-trip tests in `src/tests/api_tests.rs` pin the JSON format; change a
//! field and a test breaks.
//!
//! See `src/docs/api.md` for the full endpoint ↔ type table.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Shared error body
// ---------------------------------------------------------------------------

/// JSON error body returned by every `AppError` response in both services:
/// `{"error": "<snake_case_code>", "message": "<detail>"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// Stable machine-readable code, e.g. `invalid_state_transition`.
    pub error: String,
    /// Human-readable detail.
    pub message: String,
}

// ---------------------------------------------------------------------------
// Barbican → Citadel: operation triggers
// ---------------------------------------------------------------------------

/// Body of Citadel `POST /api/v1/inbox/{id}/create`.
///
/// Publish and delete triggers send an empty JSON object (`{}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateInboxRequest {
    /// The inbox's destination (already resolved by Barbican); Citadel
    /// refuses a name it does not know.
    pub destination: String,
    pub warehouse_path: String,
}

/// Citadel's 201 response to `POST /api/v1/inbox/{id}/create`.
///
/// Create runs synchronously in Citadel, so there is no `job_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateStartedResponse {
    pub inbox_id: String,
    pub inbox_path: String,
    pub status: String,
}

/// Citadel's 202 response to `POST /api/v1/inbox/{id}/publish` and
/// `POST /api/v1/inbox/{id}/delete`.
///
/// The 202 means the job was submitted to the executor and the inbox is
/// `Publishing`/`Deleting`; the transfer itself completes asynchronously.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStartedResponse {
    pub job_id: String,
    pub inbox_id: String,
    /// Job status at submission time (`running`).
    pub status: String,
    /// `publish` or `delete`.
    pub job_type: String,
    /// Human-readable summary. Defaulted so a Citadel that predates the field
    /// still parses.
    #[serde(default)]
    pub message: String,
}

// ---------------------------------------------------------------------------
// Citadel → Barbican: state-transition actions
// ---------------------------------------------------------------------------

/// Body of `create/start`, `publish/start` and `delete/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRequest {
    pub job_id: String,
}

/// Body of `create/progress` and `publish/progress` (both report a transfer).
///
/// Counters missing from the JSON default to 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferProgressRequest {
    pub job_id: String,
    pub phase: String,
    #[serde(default)]
    pub total_files: u64,
    #[serde(default)]
    pub processed_files: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub transferred_bytes: u64,
}

/// Body of `delete/progress`.
///
/// Counters missing from the JSON default to 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteProgressRequest {
    pub job_id: String,
    pub phase: String,
    #[serde(default)]
    pub total_files: u64,
    #[serde(default)]
    pub processed_files: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub deleted_bytes: u64,
}

/// Body of `create/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCompleteRequest {
    pub job_id: String,
    /// Physical inbox directory Citadel created.
    pub inbox_path: String,
}

/// Body of `publish/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishCompleteRequest {
    pub job_id: String,
    pub files_transferred: u64,
    pub total_bytes: u64,
    /// Accepted but unused by Barbican (neither validated nor stored); kept so
    /// the wire format stays stable.
    pub protected_path: String,
}

/// Body of `delete/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteCompleteRequest {
    pub job_id: String,
}

/// Body of `create/failure`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateFailureRequest {
    pub job_id: String,
    pub error_code: String,
    pub error_message: String,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub transferred_bytes: u64,
}

/// Body of `publish/failure`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishFailureRequest {
    pub job_id: String,
    pub error_code: String,
    pub error_message: String,
    #[serde(default)]
    pub files_transferred: u64,
    #[serde(default)]
    pub total_bytes: u64,
}

/// Body of `delete/failure`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteFailureRequest {
    pub job_id: String,
    pub error_code: String,
    pub error_message: String,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub deleted_bytes: u64,
}
