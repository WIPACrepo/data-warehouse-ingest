//! Job executor trait and implementations

use crate::config::CitadelConfig;
use crate::error::{AppError, Result};
use crate::jobs::types::{ExecutorJobState, JobType};
use crate::models::JobDB;

/// Job executor trait
#[async_trait::async_trait]
pub trait JobExecutor: Send + Sync {
    /// Start `job`. `job_key` is the job's own callback key
    /// (`jobs::job_key::derive_job_key`); the executor must hand it to the
    /// job, and only to that job, so it can sign its callbacks.
    async fn submit(&self, job: &JobDB, job_key: &str) -> Result<String>;
    async fn cancel(&self, job_id: &str) -> Result<()>;
    async fn status(&self, job_id: &str) -> Result<ExecutorJobState>;
}

/// `INBOX_PATH` and (publish only) `WAREHOUSE_PATH` for a job, shared by
/// every executor so they cannot drift.
///
/// - `INBOX_PATH` = `{inbox_base_path}/{inbox_id hex}`, where
///   `StorageManager::create_inbox` created it.
/// - `WAREHOUSE_PATH` = `{destination path}/{warehouse_path}` and
///   `CITADEL_PROTECTED_BASE_PATH` = the destination path, from the
///   destination and path snapshotted on the publish job. Delete jobs get
///   neither.
///
/// The paths are Citadel's own: the Kubernetes executor mounts the shared
/// volumes at the same paths, so no translation is needed.
///
/// Also `INBOX_OWNER_UID` (the inbox owner's uid recorded on the job), which
/// the take-ownership step needs (DESIGN_GOALS F11), and for a publish with a
/// declared size `INBOX_DECLARED_BYTES` (its byte budget, decision 26).
pub(crate) fn job_path_env(config: &CitadelConfig, job: &JobDB) -> Result<Vec<(String, String)>> {
    let inbox_path = config.inbox_base_path.join(job.inbox_id.to_hex());
    let mut env = vec![(
        "INBOX_PATH".to_string(),
        inbox_path.to_string_lossy().to_string(),
    )];
    if let Some(uid) = job.job_type.owner_uid() {
        env.push(("INBOX_OWNER_UID".to_string(), uid.to_string()));
    }
    if let JobType::PublishInbox {
        warehouse_path,
        declared_size,
        destination,
        ..
    } = &job.job_type
    {
        if let Some(bytes) = declared_size {
            env.push(("INBOX_DECLARED_BYTES".to_string(), bytes.to_string()));
        }
        let relative = common::warehouse::relative_warehouse_path(warehouse_path)
            .map_err(AppError::InvalidPublishParameters)?;
        let base = config.destinations.get(destination).ok_or_else(|| {
            AppError::InvalidPublishParameters(format!("unknown destination '{destination}'"))
        })?;
        env.push((
            "WAREHOUSE_PATH".to_string(),
            base.join(relative).to_string_lossy().to_string(),
        ));
        // The job's warehouse root: the transfer checks containment in it.
        env.push((
            "CITADEL_PROTECTED_BASE_PATH".to_string(),
            base.to_string_lossy().to_string(),
        ));
    }
    Ok(env)
}

/// Where the take-ownership step writes its report for the job
/// (`CITADEL_OWNERSHIP_REPORT`); the Kubernetes executor mounts a shared
/// `emptyDir` at its directory.
pub const OWNERSHIP_REPORT_DIR: &str = "/run/citadel";

pub mod job_volumes;
pub mod kubernetes;
pub mod mock;

pub use kubernetes::KubernetesExecutor;
pub use mock::MockExecutor;
