//! Mock job executor for testing
//!
//! Spawns local processes instead of Kubernetes Jobs.
//! Tracks running processes for cancellation.

use crate::config::{CitadelConfig, InboxOwnership};
use crate::error::Result;
use crate::jobs::executor::JobExecutor;
use crate::jobs::types::{ExecutorJobState, JobStatus};
use crate::models::JobDB;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

/// Mock executor that spawns local processes
pub struct MockExecutor {
    config: CitadelConfig,
    /// Running jobs tracked by job_id -> spawn timestamp
    running_jobs: Arc<RwLock<HashMap<String, chrono::DateTime<chrono::Utc>>>>,
    /// Completed job status map
    completed_jobs: Arc<RwLock<HashMap<String, JobStatus>>>,
    /// PIDs of spawned `citadel-job` processes, for `cancel`.
    pids: Arc<RwLock<HashMap<String, u32>>>,
}

impl MockExecutor {
    pub fn new(config: CitadelConfig) -> Self {
        Self {
            config,
            running_jobs: Arc::new(RwLock::new(HashMap::new())),
            completed_jobs: Arc::new(RwLock::new(HashMap::new())),
            pids: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Get the path to the citadel-job binary
    fn get_job_binary(&self) -> Option<std::path::PathBuf> {
        // Try common locations for the binary
        let candidates = vec![
            // Check target/debug or target/release
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|p| p.join("citadel-job"))),
            // Check the binary name from config
            Some(std::path::PathBuf::from(&self.config.job_binary)),
        ];

        for candidate in candidates {
            if let Some(path) = candidate
                && path.exists()
            {
                return Some(path);
            }
        }

        None
    }

    /// The init-container step of a Kubernetes job pod, run locally
    /// (DESIGN_GOALS F11): `citadel-job take-ownership`, waited for, with
    /// its report in the temp directory. Returns the report path for the
    /// main run, which checks it (a failed or missing report fails the job
    /// with its code). Taking ownership needs `CAP_CHOWN`, so outside root
    /// this only works with `CITADEL_INBOX_OWNERSHIP=off` (testing mode),
    /// which skips it.
    async fn take_ownership(
        &self,
        binary: &std::path::Path,
        job: &JobDB,
        env: &[(String, String)],
    ) -> String {
        let report = std::env::temp_dir().join(format!("citadel-ownership-{}.json", job.job_id));
        let _ = std::fs::remove_file(&report);
        let report = report.to_string_lossy().to_string();
        match tokio::process::Command::new(binary)
            .arg("take-ownership")
            .envs(env.iter().cloned())
            .env("CITADEL_OWNERSHIP_REPORT", &report)
            .status()
            .await
        {
            Ok(status) if status.success() => {}
            Ok(status) => warn!(
                "take-ownership for job {} exited with {}",
                job.job_id, status
            ),
            Err(e) => warn!("Cannot run take-ownership for job {}: {}", job.job_id, e),
        }
        report
    }

    /// Build environment variables for the job process
    fn build_job_env(&self, job: &JobDB) -> Result<Vec<(String, String)>> {
        let job_type_str = match &job.job_type {
            crate::jobs::types::JobType::PublishInbox { .. } => "publish_inbox",
            crate::jobs::types::JobType::DeleteInbox { .. } => "delete_inbox",
        };

        let mut env = vec![
            ("JOB_ID".to_string(), job.job_id.clone()),
            ("JOB_TYPE".to_string(), job_type_str.to_string()),
            ("INBOX_ID".to_string(), job.inbox_id.to_string()),
            (
                "CITADEL_CALLBACK_URL".to_string(),
                format!(
                    "http://localhost:{}/api/v1/job/callback",
                    self.config.bind_address.split(':').nth(1).unwrap_or("8081")
                ),
            ),
            (
                "CITADEL_TRANSFER_PARALLELISM".to_string(),
                self.config.transfer_parallelism.to_string(),
            ),
            (
                "CITADEL_TRANSFER_CHUNK_SIZE_MB".to_string(),
                self.config.transfer_chunk_size_mb.to_string(),
            ),
            (
                "CITADEL_PROGRESS_UPDATE_INTERVAL_SECS".to_string(),
                self.config.progress_update_interval_secs.to_string(),
            ),
            // No MongoDB settings (architecture decision 13), as in a pod.
        ];

        // Forward the protected base path and inbox security settings so the
        // job validates and transfers with the same configuration as this
        // Citadel instance.
        for (name, value) in self.config.inbox_env_vars() {
            env.push((name, value));
        }

        // INBOX_PATH / WAREHOUSE_PATH: same rules as the Kubernetes executor.
        env.extend(super::job_path_env(&self.config, job)?);

        Ok(env)
    }
}

/// Write `job_key` to a new file readable only by this user, for the job
/// process (`CITADEL_JOB_KEY_FILE`).
fn write_job_key_file(job_id: &str, job_key: &str) -> Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = std::env::temp_dir().join(format!("citadel-job-key-{job_id}"));
    let _ = std::fs::remove_file(&path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(job_key.as_bytes()).map(|()| f))
        .map_err(|e| {
            crate::error::AppError::InternalError(format!(
                "Cannot write the key file for job {job_id}: {e}"
            ))
        })?;
    let _ = file.flush();
    Ok(path)
}

#[async_trait::async_trait]
impl JobExecutor for MockExecutor {
    async fn submit(&self, job: &JobDB, job_key: &str) -> Result<String> {
        info!("Mock executor submitting job {}", job.job_id);

        // Build environment for the job
        let env_vars = self.build_job_env(job)?;

        // Try to spawn the binary
        let binary_path = self.get_job_binary();
        let mut env_vars = env_vars;
        // The job's own key, in a file only we can read (as the Kubernetes
        // executor's per-job Secret). Removed when the process exits.
        let key_file = match binary_path {
            Some(_) => {
                let path = write_job_key_file(&job.job_id, job_key)?;
                env_vars.push((
                    "CITADEL_JOB_KEY_FILE".to_string(),
                    path.to_string_lossy().to_string(),
                ));
                Some(path)
            }
            None => None,
        };
        if let Some(ref path) = binary_path
            && self.config.inbox_ownership == InboxOwnership::Enforce
        {
            env_vars.push((
                "CITADEL_OWNERSHIP_REPORT".to_string(),
                self.take_ownership(path, job, &env_vars).await,
            ));
        }
        let _spawn_result = if let Some(ref path) = binary_path {
            match tokio::process::Command::new(path)
                .envs(env_vars.clone())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(mut child) => {
                    let pid = child.id().unwrap_or(0);
                    if pid != 0 {
                        self.pids.write().await.insert(job.job_id.clone(), pid);
                    }
                    info!(
                        "Mock executor spawned process for job {} (PID: {})",
                        job.job_id, pid
                    );

                    // Spawn a background task to monitor the child process
                    let job_id = job.job_id.clone();
                    let completed_jobs = self.completed_jobs.clone();
                    let running_jobs = self.running_jobs.clone();
                    let pids = self.pids.clone();

                    let key_file = key_file.clone();
                    tokio::spawn(async move {
                        let waited = child.wait().await;
                        pids.write().await.remove(&job_id);
                        if let Some(path) = key_file {
                            let _ = std::fs::remove_file(path);
                        }
                        match waited {
                            Ok(status) => {
                                let final_status = if status.success() {
                                    JobStatus::Completed
                                } else {
                                    JobStatus::Failed
                                };
                                info!(
                                    "Mock process for job {} exited with status: {:?}",
                                    job_id, final_status
                                );

                                let mut completed = completed_jobs.write().await;
                                completed.insert(job_id.clone(), final_status);

                                // Remove from running
                                let mut running = running_jobs.write().await;
                                running.remove(&job_id);
                            }
                            Err(e) => {
                                warn!("Mock process for job {} failed to wait: {}", job_id, e);
                                let mut completed = completed_jobs.write().await;
                                completed.insert(job_id.clone(), JobStatus::Failed);

                                let mut running = running_jobs.write().await;
                                running.remove(&job_id);
                            }
                        }
                    });

                    Some(true)
                }
                Err(e) => {
                    warn!("Failed to spawn mock process for job {}: {}", job.job_id, e);
                    Some(false)
                }
            }
        } else {
            warn!(
                "citadel-job binary not found, job {} will be tracked but not executed",
                job.job_id
            );
            None
        };

        // Track the job as running
        let mut running = self.running_jobs.write().await;
        running.insert(job.job_id.clone(), chrono::Utc::now());
        drop(running);

        Ok(job.job_id.clone())
    }

    /// Stop the job's process with SIGTERM, as Kubernetes does to a pod
    ///. `citadel-job` then stops its transfer and
    /// reports `cancelled`; its exit is recorded by the monitor task. A job
    /// with no live process is marked `Cancelled` directly.
    async fn cancel(&self, job_id: &str) -> Result<()> {
        info!("Mock executor cancelling job {}", job_id);

        if let Some(pid) = self.pids.read().await.get(job_id).copied() {
            use nix::sys::signal::{Signal, kill};
            use nix::unistd::Pid;
            return match kill(Pid::from_raw(pid as i32), Signal::SIGTERM) {
                // ESRCH: the process already exited; the monitor records it.
                Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
                Err(e) => Err(crate::error::AppError::InternalError(format!(
                    "Failed to signal job {job_id} (PID {pid}): {e}"
                ))),
            };
        }

        // No process (binary not found, or already gone).
        self.completed_jobs
            .write()
            .await
            .insert(job_id.to_string(), JobStatus::Cancelled);
        self.running_jobs.write().await.remove(job_id);
        Ok(())
    }

    async fn status(&self, job_id: &str) -> Result<ExecutorJobState> {
        if let Some(status) = self.completed_jobs.read().await.get(job_id) {
            return Ok(match status {
                JobStatus::Completed => ExecutorJobState::Succeeded,
                // Non-zero exit, or cancelled without a process.
                _ => ExecutorJobState::Failed,
            });
        }
        if self.running_jobs.read().await.contains_key(job_id) {
            return Ok(ExecutorJobState::Running);
        }
        // Unknown here (e.g. Citadel restarted): it used to read as `Running`
        // forever.
        Ok(ExecutorJobState::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mock_executor_new() {
        let config = CitadelConfig::default();
        let executor = MockExecutor::new(config);
        assert!(executor.running_jobs.blocking_read().is_empty());
        assert!(executor.completed_jobs.blocking_read().is_empty());
    }

    #[tokio::test]
    async fn test_mock_executor_cancel() {
        let config = CitadelConfig::default();
        let executor = MockExecutor::new(config);

        let result = executor.cancel("test-job-123").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_mock_executor_status_not_found() {
        let config = CitadelConfig::default();
        let executor = MockExecutor::new(config);

        // An unknown job is NotFound (it used to read as Running).
        let result = executor.status("test-job-123").await;
        assert_eq!(result.unwrap(), ExecutorJobState::NotFound);
    }

    #[tokio::test]
    async fn test_mock_executor_status_completed() {
        let config = CitadelConfig::default();
        let executor = MockExecutor::new(config);

        // Mark as completed
        {
            let mut completed = executor.completed_jobs.write().await;
            completed.insert("test-job-123".to_string(), JobStatus::Completed);
        } // drop write lock before acquiring read lock

        let result = executor.status("test-job-123").await;
        assert_eq!(result.unwrap(), ExecutorJobState::Succeeded);
    }

    #[test]
    fn test_build_job_env() {
        let config = CitadelConfig::default();
        let executor = MockExecutor::new(config);

        let inbox_id = mongodb::bson::oid::ObjectId::new();
        let job = JobDB::new(
            "test-job".to_string(),
            inbox_id,
            crate::jobs::types::JobType::PublishInbox {
                inbox_id,
                notify_catalog: true,
                notify_lta: true,
                warehouse_path: "/exp/run1".to_string(),
                owner_uid: Some(5000),
                declared_size: None,
                destination: "warehouse".to_string(),
            },
            "mock",
        );

        let env_vars = executor.build_job_env(&job).unwrap();
        let env_map: HashMap<String, String> = env_vars.into_iter().collect();

        // The destination is the inbox's warehouse_path under the
        // protected base, not `{protected_base}/{inbox_id}`.
        assert_eq!(
            env_map.get("INBOX_PATH").map(String::as_str),
            Some(format!("./data/inboxes/{}", inbox_id.to_hex()).as_str())
        );
        assert_eq!(
            env_map.get("WAREHOUSE_PATH").map(String::as_str),
            Some("./data/protected/exp/run1")
        );

        assert_eq!(env_map.get("JOB_ID"), Some(&"test-job".to_string()));
        assert_eq!(env_map.get("JOB_TYPE"), Some(&"publish_inbox".to_string()));
        assert_eq!(
            env_map.get("CITADEL_TRANSFER_PARALLELISM"),
            Some(&"4".to_string())
        );
        assert_eq!(
            env_map.get("CITADEL_TRANSFER_CHUNK_SIZE_MB"),
            Some(&"16".to_string())
        );
        assert_eq!(
            env_map.get("CITADEL_PROGRESS_UPDATE_INTERVAL_SECS"),
            Some(&"30".to_string())
        );
        assert!(
            !env_map.keys().any(|k| k.contains("MONGODB")),
            "no MongoDB settings for the job: {env_map:?}"
        );
    }

    /// Delete jobs only touch the inbox: no WAREHOUSE_PATH is sent.
    #[test]
    fn test_build_job_env_delete_has_no_warehouse_path() {
        let executor = MockExecutor::new(CitadelConfig::default());
        let inbox_id = mongodb::bson::oid::ObjectId::new();
        let job = JobDB::new(
            "del".to_string(),
            inbox_id,
            crate::jobs::types::JobType::DeleteInbox {
                inbox_id,
                owner_uid: Some(5000),
            },
            "mock",
        );
        let env: HashMap<String, String> =
            executor.build_job_env(&job).unwrap().into_iter().collect();
        assert!(env.contains_key("INBOX_PATH"));
        assert!(!env.contains_key("WAREHOUSE_PATH"));
    }

    /// A publish job whose path is unusable (e.g. written before the field
    /// existed) is refused at submit instead of writing somewhere arbitrary.
    #[test]
    fn test_build_job_env_rejects_unusable_warehouse_path() {
        let executor = MockExecutor::new(CitadelConfig::default());
        let inbox_id = mongodb::bson::oid::ObjectId::new();
        for bad in ["", "../escape"] {
            let job = JobDB::new(
                "p".to_string(),
                inbox_id,
                crate::jobs::types::JobType::PublishInbox {
                    inbox_id,
                    notify_catalog: true,
                    notify_lta: true,
                    warehouse_path: bad.to_string(),
                    owner_uid: Some(5000),
                    declared_size: None,
                    destination: "warehouse".to_string(),
                },
                "mock",
            );
            assert!(executor.build_job_env(&job).is_err(), "{bad:?}");
        }
    }

    /// Cancel really stops the process (SIGTERM), instead of only
    /// marking the job cancelled while the transfer kept running.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_cancel_sends_sigterm_to_the_process() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-citadel-job");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let executor = MockExecutor::new(CitadelConfig {
            job_binary: script.to_string_lossy().to_string(),
            ..CitadelConfig::default()
        });
        let inbox_id = mongodb::bson::oid::ObjectId::new();
        let job = JobDB::new(
            "cancel-me".to_string(),
            inbox_id,
            crate::jobs::types::JobType::DeleteInbox {
                inbox_id,
                owner_uid: Some(5000),
            },
            "mock",
        );
        executor.submit(&job, "key").await.unwrap();
        let pid = executor.pids.read().await.get("cancel-me").copied();
        assert!(pid.is_some(), "the process must be tracked");

        executor.cancel("cancel-me").await.unwrap();

        // The process exits on SIGTERM (non-zero), well before `sleep 30`.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let status = executor.status("cancel-me").await.unwrap();
            if status != ExecutorJobState::Running {
                assert_eq!(status, ExecutorJobState::Failed);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "process still running"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(executor.pids.read().await.get("cancel-me").is_none());
    }
}
