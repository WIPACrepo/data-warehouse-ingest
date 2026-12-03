//! Job types and status definitions

use chrono::{DateTime, Utc};
use mongodb::bson::oid::ObjectId;
use serde::{Deserialize, Serialize};

/// Job types that Citadel can execute
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobType {
    PublishInbox {
        inbox_id: ObjectId,
        notify_catalog: bool,
        notify_lta: bool,
        /// The inbox's `warehouse_path` when the job was created: the publish
        /// destination is `{CITADEL_PROTECTED_BASE_PATH}/{warehouse_path}`
        ///. Empty on job documents written before
        /// this field existed; such jobs are never resubmitted.
        #[serde(default)]
        warehouse_path: String,
        /// The inbox owner's uid (`InboxDB.owner.uid`) when the job was
        /// created. The job's take-ownership step accepts entries owned by
        /// this uid (DESIGN_GOALS F11). `None` only on job documents written
        /// before ownership existed.
        #[serde(default)]
        owner_uid: Option<u32>,
        /// The inbox's declared size in bytes (`InboxDB.size`) when the job
        /// was created; `None` when it declared `0` (not declared). The
        /// publish may write at most this plus
        /// `CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT`, and never more
        /// than `CITADEL_INBOX_MAX_TOTAL_BYTES` (architecture decision 26).
        #[serde(default)]
        declared_size: Option<u64>,
        /// The inbox's destination (`InboxDB.destination`) when the job was
        /// created: the publish lands in `{destination path}/{warehouse_path}`
        /// (architecture decision 28).
        destination: String,
    },
    DeleteInbox {
        inbox_id: ObjectId,
        /// See `PublishInbox::owner_uid`.
        #[serde(default)]
        owner_uid: Option<u32>,
    },
}

impl JobType {
    /// The inbox owner's uid recorded on the job (see `owner_uid`).
    pub fn owner_uid(&self) -> Option<u32> {
        match self {
            JobType::PublishInbox { owner_uid, .. } | JobType::DeleteInbox { owner_uid, .. } => {
                *owner_uid
            }
        }
    }
}

/// Why a `citadel-job` run failed, sent in its callback so Citadel records
/// a specific code instead of the generic `job_execution_failed` (e.g. the
/// take-ownership codes in `storage::ownership`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerFailure {
    pub code: String,
    pub message: String,
}

/// Job status in the lifecycle
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelling,
    Cancelled,
    TimedOut,
}

/// Job progress information
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct JobProgress {
    pub total_files: usize,
    pub processed_files: usize,
    pub total_bytes: u64,
    pub processed_bytes: u64,
    pub phase: String,
    pub last_updated: DateTime<Utc>,
}

/// Job executor information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobExecutorInfo {
    #[serde(rename = "type")]
    pub executor_type: String,
    pub executor_id: Option<String>,
}

/// What the executor knows about a job.
///
/// `citadel-job` exits 0 only when its transfer/delete succeeded, so
/// `Succeeded` means the work was committed. `NotFound` means the executor
/// has no record (Kubernetes removed the finished Job after its TTL, a
/// cancel deleted it, or the mock executor restarted): the outcome must then
/// come from other evidence. It used to be reported as `Completed` (K8s) or
/// `Running` (mock).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutorJobState {
    Running,
    Succeeded,
    Failed,
    NotFound,
}

/// Job record for queue management
#[derive(Debug, Clone)]
pub struct Job {
    pub job_id: String,
    pub inbox_id: ObjectId,
    pub job_type: JobType,
    pub created_at: DateTime<Utc>,
}
