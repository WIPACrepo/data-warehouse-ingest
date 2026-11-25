//! Citadel-specific data models

use chrono::{DateTime, Utc};
use mongodb::bson::oid::ObjectId;
use serde::{Deserialize, Serialize};

// Re-export job types from jobs::types to avoid duplication
pub use crate::jobs::types::{JobExecutorInfo, JobProgress, JobStatus, JobType};

/// Job error information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobError {
    pub code: String,
    pub message: String,
    pub timestamp: DateTime<Utc>,
}

/// Job result information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobResult {
    pub success: bool,
    pub files_transferred: usize,
    pub total_bytes: u64,
    pub completed_at: DateTime<Utc>,
}

/// Job record stored in MongoDB
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobDB {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub job_id: String, // Unique job identifier
    pub inbox_id: ObjectId,
    pub job_type: JobType,
    pub status: JobStatus,
    pub version: u32, // Optimistic locking version
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub executor: JobExecutorInfo,
    pub progress: Option<JobProgress>,
    pub errors: Vec<JobError>,
    pub result: Option<JobResult>,
    pub timeout_at: Option<DateTime<Utc>>,
    /// When `POST /api/v1/job/{job_id}/cancel` moved the job to `cancelling`;
    /// the poller finishes the cancel `CITADEL_JOB_CANCEL_GRACE_SECS` later
    /// if the job has not reported (REVIEW.md rev. 2, B11).
    #[serde(default)]
    pub cancel_requested_at: Option<DateTime<Utc>>,
    /// Set once Barbican needs nothing more for this finished job (it
    /// accepted the final transition, or the inbox already left this job).
    /// The poller's self-heal step reads only finished jobs without it
    /// (REVIEW.md rev. 2, B15).
    #[serde(default)]
    pub barbican_synced_at: Option<DateTime<Utc>>,
}

impl JobDB {
    /// Create a new queued job
    pub fn new(job_id: String, inbox_id: ObjectId, job_type: JobType, executor_type: &str) -> Self {
        let now = Utc::now();
        Self {
            id: None,
            job_id,
            inbox_id,
            job_type,
            status: JobStatus::Queued,
            version: 0,
            created_at: now,
            updated_at: now,
            executor: JobExecutorInfo {
                executor_type: executor_type.to_string(),
                executor_id: None,
            },
            progress: None,
            errors: Vec::new(),
            result: None,
            timeout_at: None,
            cancel_requested_at: None,
            barbican_synced_at: None,
        }
    }
}

/// Callback nonce for replay attack prevention.
///
/// Dates are stored as **BSON dates**, not the RFC 3339 strings plain serde
/// produces: MongoDB's TTL index on `expires_at` ignores non-date values, so
/// with strings no nonce was ever removed (REVIEW.md rev. 2, B9). `nonce` has
/// a unique index (`db::NONCE_UNIQUE_INDEX`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallbackNonceDB {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub nonce: String,
    #[serde(with = "bson::serde_helpers::chrono_datetime_as_bson_datetime")]
    pub created_at: DateTime<Utc>,
    /// When the nonce may be reused: the request timestamp plus the
    /// timestamp acceptance window (`handlers::job_callback::nonce_expiry`).
    #[serde(with = "bson::serde_helpers::chrono_datetime_as_bson_datetime")]
    pub expires_at: DateTime<Utc>,
}

impl CallbackNonceDB {
    /// A nonce recorded now that expires at `expires_at`.
    pub fn new(nonce: String, expires_at: DateTime<Utc>) -> Self {
        Self {
            id: None,
            nonce,
            created_at: Utc::now(),
            expires_at,
        }
    }
}

/// File information for transfer results
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub size: u64,
    pub checksum: String,
}

/// Transfer result from storage operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferResult {
    pub success: bool,
    pub files_transferred: Vec<FileInfo>,
    pub files_failed: Vec<FileInfo>,
    pub total_bytes: u64,
    pub partial_cleanup_completed: bool,
}
