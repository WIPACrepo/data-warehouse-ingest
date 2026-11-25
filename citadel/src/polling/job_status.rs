//! Background job-status poller.
//!
//! Each tick (`CITADEL_JOB_STATUS_POLL_INTERVAL_SECS`):
//! 1. **Settle finished jobs whose callback was missed** (B15): ask the
//!    executor; `Succeeded` → completed, `Failed` → failed, `NotFound` → read
//!    the outcome from the shared storage.
//! 2. **Time out** jobs older than `CITADEL_JOB_MAX_DURATION_SECS`.
//! 3. **Cancel stuck `queued` jobs**, then **finish cancels** that never
//!    reported (B11), using the same storage evidence (a job that committed
//!    ends `completed`).
//! 4. **Self-heal** Barbican for finished jobs it has not yet accepted
//!    (`barbican_synced_at` unset), so a lost transition is retried without
//!    re-reading every finished job forever (B15).
//!
//! Every terminal outcome goes through [`crate::jobs::finish::finish_job`],
//! the same path as the callback.

use crate::AppState;
use crate::error::Result;
use crate::jobs::finish::{
    BarbicanSync, CANCELLED_CODE, Outcome, TOO_MANY_INTERRUPTIONS_CODE, finish_job,
    forward_terminal_transition, mark_barbican_synced, storage_shows_success,
};
use crate::jobs::types::{ExecutorJobState, JobStatus, JobType};
use crate::models::JobDB;
use futures::StreamExt;
use mongodb::bson::doc;
use tokio::time::{Duration, interval};
use tracing::{error, info, warn};

/// Background poller for job status.
pub struct JobStatusPoller {
    state: AppState,
}

impl JobStatusPoller {
    /// A poller acting with the service's state (executor, Barbican client,
    /// notifiers, metrics, database).
    pub fn new(state: AppState) -> Self {
        Self { state }
    }

    /// Start background polling loop
    pub async fn run(self) -> Result<()> {
        // CITADEL_JOB_STATUS_POLL_INTERVAL_SECS (default 30; validated >= 1).
        let poll_interval =
            Duration::from_secs(self.state.config.job_status_poll_interval_secs.max(1));
        let mut ticker = interval(poll_interval);

        info!(
            "Job status poller started (interval: {}s)",
            poll_interval.as_secs()
        );

        loop {
            ticker.tick().await;
            if let Err(e) = self.poll_once().await {
                warn!("Job status poller tick failed: {}", e);
            }
        }
    }

    /// Serialize JobStatus to a string for MongoDB queries
    fn status_to_string(status: JobStatus) -> String {
        crate::jobs::finish::status_str(&status).to_string()
    }

    /// One poller tick. Public so integration tests can drive the poller
    /// without waiting for its interval.
    pub async fn poll_once(&self) -> Result<()> {
        let jobs_coll = crate::db::jobs_collection(&self.state.db_client, &self.state.config);
        self.settle_finished_jobs(&jobs_coll).await?;
        self.detect_timed_out_jobs(&jobs_coll).await?;
        self.cancel_stale_queued_jobs(&jobs_coll).await?;
        self.finalize_cancelling_jobs(&jobs_coll).await?;
        self.reconcile_inbox_transition(&jobs_coll).await?;
        Ok(())
    }

    async fn find_jobs(
        jobs_coll: &mongodb::Collection<JobDB>,
        filter: mongodb::bson::Document,
    ) -> Result<Vec<JobDB>> {
        let mut cursor = jobs_coll.find(filter).await.map_err(|e| {
            crate::error::AppError::DatabaseError(format!("Failed to query jobs: {}", e))
        })?;
        let mut jobs = Vec::new();
        while let Some(job) = cursor.next().await.transpose().map_err(|e| {
            crate::error::AppError::DatabaseError(format!("Failed to iterate jobs: {}", e))
        })? {
            jobs.push(job);
        }
        Ok(jobs)
    }

    /// Settle `running` jobs that finished without a callback (REVIEW.md
    /// rev. 2, B15). This used to mark every finished job `failed`, so a
    /// successful publish whose callback was lost ended with Barbican
    /// `publish_failure` for data that had been committed.
    async fn settle_finished_jobs(&self, jobs_coll: &mongodb::Collection<JobDB>) -> Result<()> {
        let running = Self::find_jobs(
            jobs_coll,
            doc! { "status": Self::status_to_string(JobStatus::Running) },
        )
        .await?;
        for job in running {
            let state = match self.state.executor.status(&job.job_id).await {
                Ok(state) => state,
                Err(e) => {
                    warn!("Executor status of job {} unavailable: {}", job.job_id, e);
                    continue;
                }
            };
            let outcome = match state {
                ExecutorJobState::Running => continue,
                ExecutorJobState::Succeeded => {
                    warn!("Job {} succeeded but its callback was missed", job.job_id);
                    recovered_success(&job)
                }
                ExecutorJobState::Failed => {
                    warn!("Job {} failed and its callback was missed", job.job_id);
                    Outcome::ended(
                        JobStatus::Failed,
                        "job_failed_no_callback",
                        "The executor reports the job failed; its callback was missed",
                    )
                }
                ExecutorJobState::NotFound => {
                    if storage_shows_success(&self.state.config, &job).await {
                        warn!(
                            "Job {} is gone from the executor; storage shows it succeeded",
                            job.job_id
                        );
                        recovered_success(&job)
                    } else {
                        warn!(
                            "Job {} is gone from the executor; storage shows no result",
                            job.job_id
                        );
                        Outcome::ended(
                            JobStatus::Failed,
                            "job_lost",
                            "The executor no longer knows the job and storage shows no \
                             committed result",
                        )
                    }
                }
            };
            if let Err(e) = finish_job(&self.state, &job, outcome).await {
                error!("Failed to settle job {}: {}", job.job_id, e);
            }
        }
        Ok(())
    }

    /// Detect jobs that have exceeded their maximum duration
    async fn detect_timed_out_jobs(&self, jobs_coll: &mongodb::Collection<JobDB>) -> Result<()> {
        let now = chrono::Utc::now();
        let cutoff =
            now - chrono::Duration::seconds(self.state.config.job_max_duration_secs as i64);

        let filter = doc! {
            "status": {
                "$in": [
                    Self::status_to_string(JobStatus::Running),
                    Self::status_to_string(JobStatus::Queued),
                ]
            },
            "created_at": {
                "$lt": cutoff.to_rfc3339(),
            }
        };

        let mut cursor = jobs_coll.find(filter).await.map_err(|e| {
            crate::error::AppError::DatabaseError(format!(
                "Failed to query for timed out jobs: {}",
                e
            ))
        })?;

        let mut timed_out_count = 0;
        while let Some(job) = cursor.next().await.transpose().map_err(|e| {
            crate::error::AppError::DatabaseError(format!(
                "Failed to iterate timed out jobs: {}",
                e
            ))
        })? {
            warn!(
                "Job {} has exceeded max duration ({}s), marking as timed out",
                job.job_id, self.state.config.job_max_duration_secs
            );

            // Cancel the job in the executor
            if let Err(e) = self.state.executor.cancel(&job.job_id).await {
                error!("Failed to cancel timed out job {}: {}", job.job_id, e);
            }

            // Update job status in MongoDB (version-conditional optimistic
            // lock — P2.3). The filter uses the version read when the job was
            // fetched plus `$inc version`, so a concurrent writer cannot
            // silently clobber this timeout.
            let update = doc! {
                "$set": {
                    "status": Self::status_to_string(JobStatus::TimedOut),
                    "updated_at": now.to_rfc3339(),
                },
                "$inc": {
                    "version": 1,
                },
                "$push": {
                    "errors": {
                        "code": "job_timeout",
                        "message": format!("Job exceeded max duration of {} seconds", self.state.config.job_max_duration_secs),
                        "timestamp": now.to_rfc3339(),
                    }
                }
            };

            let query = doc! { "job_id": &job.job_id, "version": job.version };
            let outcome = jobs_coll.update_one(query, update).await.map_err(|e| {
                crate::error::AppError::DatabaseError(format!(
                    "Failed to update timed out job: {}",
                    e
                ))
            })?;
            if outcome.matched_count == 0 {
                // Concurrently modified — leave it for a later tick.
                warn!(
                    "Timed-out job {} changed concurrently; skipping status update",
                    job.job_id
                );
            } else {
                timed_out_count += 1;
            }
        }

        if timed_out_count > 0 {
            info!("Timed out {} jobs", timed_out_count);
        }

        Ok(())
    }

    /// Cancel jobs stuck in `queued` (REVIEW.md rev. 2, B11).
    ///
    /// A `queued` job older than `STALE_QUEUED_AFTER_SECS` means the start
    /// sequence never finished: Citadel died part-way, or the job was
    /// submitted but recording `running` failed. It is moved to `cancelling`
    /// (version-conditional) and the executor is asked to stop it by job id;
    /// `finalize_cancelling_jobs` then finishes it after the grace period and
    /// tells Barbican, unless the job reports first. The executor's status is
    /// deliberately not used to "repair" the job to `running`: Kubernetes
    /// reports a missing Job as `Completed` (B15).
    async fn cancel_stale_queued_jobs(&self, jobs_coll: &mongodb::Collection<JobDB>) -> Result<()> {
        use crate::handlers::job_start::{STALE_QUEUED_AFTER_SECS, is_stale_queued};
        let mut cursor = jobs_coll
            .find(doc! { "status": Self::status_to_string(JobStatus::Queued) })
            .await
            .map_err(|e| {
                crate::error::AppError::DatabaseError(format!("Failed to query queued jobs: {}", e))
            })?;

        let now = chrono::Utc::now();
        while let Some(job) = cursor.next().await.transpose().map_err(|e| {
            crate::error::AppError::DatabaseError(format!("Failed to iterate jobs: {}", e))
        })? {
            if !is_stale_queued(job.created_at, now) {
                continue;
            }
            let update = doc! {
                "$set": {
                    "status": Self::status_to_string(JobStatus::Cancelling),
                    "cancel_requested_at": now.to_rfc3339(),
                    "updated_at": now.to_rfc3339(),
                },
                "$inc": { "version": 1 },
                "$push": { "errors": {
                    "code": "stale_queued",
                    "message": format!(
                        "Job stayed queued for over {} s (start sequence did not finish); cancelling",
                        STALE_QUEUED_AFTER_SECS
                    ),
                    "timestamp": now.to_rfc3339(),
                } },
            };
            match jobs_coll
                .update_one(
                    doc! { "job_id": &job.job_id, "version": job.version },
                    update,
                )
                .await
            {
                Ok(r) if r.matched_count == 1 => {}
                Ok(_) => continue, // changed concurrently (e.g. its callback)
                Err(e) => {
                    error!("Failed to cancel stale queued job {}: {}", job.job_id, e);
                    continue;
                }
            }
            warn!("Job {} was stuck in queued; cancelling it", job.job_id);
            // Errors are retried by `finalize_cancelling_jobs`.
            if let Err(e) = self.state.executor.cancel(&job.job_id).await {
                warn!("Stopping stale queued job {} failed: {}", job.job_id, e);
            }
        }
        Ok(())
    }

    /// Finish cancels that the job never reported (REVIEW.md rev. 2, B11).
    ///
    /// A `cancelling` job normally ends through its own callback. If none
    /// arrives within `CITADEL_JOB_CANCEL_GRACE_SECS` of the request (pod
    /// killed hard, callback lost), the poller:
    /// 1. asks the executor to stop the job again (idempotent); on error the
    ///    job is left for the next tick, since the work may still be running;
    /// 2. reads the outcome from storage (B15): a job that committed before
    ///    it was stopped ends `completed`, otherwise `cancelled`;
    /// 3. finishes it through `finish_job` (Barbican `*_complete`, or
    ///    `*_failure` with code `cancelled`).
    async fn finalize_cancelling_jobs(&self, jobs_coll: &mongodb::Collection<JobDB>) -> Result<()> {
        let cancelling = Self::find_jobs(
            jobs_coll,
            doc! { "status": Self::status_to_string(JobStatus::Cancelling) },
        )
        .await?;
        let now = chrono::Utc::now();
        let grace = chrono::Duration::seconds(self.state.config.job_cancel_grace_secs as i64);
        for job in cancelling {
            let requested = job.cancel_requested_at.unwrap_or(job.updated_at);
            if now - requested < grace {
                continue;
            }
            if let Err(e) = self.state.executor.cancel(&job.job_id).await {
                warn!(
                    "Cancel of job {}: stopping it failed again ({}); retrying next tick",
                    job.job_id, e
                );
                continue;
            }
            let outcome = if storage_shows_success(&self.state.config, &job).await {
                warn!(
                    "Job {} committed before its cancel took effect; finishing it as completed",
                    job.job_id
                );
                recovered_success(&job)
            } else if job
                .errors
                .iter()
                .any(|e| e.code == TOO_MANY_INTERRUPTIONS_CODE)
            {
                // Stopped by Citadel after too many cluster interruptions (B16).
                Outcome::ended(
                    JobStatus::Failed,
                    TOO_MANY_INTERRUPTIONS_CODE,
                    "Interrupted too often; the job was stopped",
                )
                .with_barbican_code(TOO_MANY_INTERRUPTIONS_CODE)
            } else {
                Outcome::ended(
                    JobStatus::Cancelled,
                    CANCELLED_CODE,
                    "Cancelled; the job did not report within the grace period",
                )
            };
            match finish_job(&self.state, &job, outcome).await {
                Ok(true) => info!("Finalized cancel of job {}", job.job_id),
                Ok(false) => {} // its callback finished it first
                Err(e) => error!("Failed to finalize cancel of job {}: {}", job.job_id, e),
            }
        }
        Ok(())
    }

    /// Self-heal Barbican for finished jobs it has not accepted yet.
    ///
    /// Reads only terminal jobs without `barbican_synced_at` (B15; this used
    /// to re-read every finished job on every tick). For each:
    /// - inbox gone, or no longer `publishing`/`deleting` under this job →
    ///   nothing to heal: mark synced;
    /// - otherwise re-send the matching transition (same codes as the
    ///   callback) and mark synced once Barbican accepts or definitely
    ///   rejects it. Transport errors leave it for the next tick.
    async fn reconcile_inbox_transition(
        &self,
        jobs_coll: &mongodb::Collection<JobDB>,
    ) -> Result<()> {
        let terminal: Vec<String> = [
            JobStatus::Completed,
            JobStatus::Failed,
            JobStatus::TimedOut,
            JobStatus::Cancelled,
        ]
        .into_iter()
        .map(Self::status_to_string)
        .collect();
        let unsynced = Self::find_jobs(
            jobs_coll,
            doc! { "status": { "$in": terminal }, "barbican_synced_at": null },
        )
        .await?;

        let inboxes_coll = crate::db::inboxes_collection(&self.state.db_client, &self.state.config);
        for job in unsynced {
            let inbox = match inboxes_coll.find_one(doc! { "_id": job.inbox_id }).await {
                Ok(inbox) => inbox,
                Err(e) => {
                    warn!("Self-heal: inbox {} lookup failed: {}", job.inbox_id, e);
                    continue;
                }
            };
            let in_progress = match (&job.job_type, &inbox) {
                (JobType::PublishInbox { .. }, Some(i)) => {
                    i.status == common::InboxStatus::Publishing
                }
                (JobType::DeleteInbox { .. }, Some(i)) => i.status == common::InboxStatus::Deleting,
                (_, None) => false,
            };
            let ours = inbox
                .as_ref()
                .is_some_and(|i| i.current_job_id.as_deref() == Some(job.job_id.as_str()));
            if !(in_progress && ours) {
                mark_barbican_synced(&self.state, &job.job_id).await;
                continue;
            }

            warn!(
                "Self-heal: inbox {} still in progress under finished job {} ({:?}); re-sending",
                job.inbox_id, job.job_id, job.status
            );
            let (files, bytes) = job
                .result
                .as_ref()
                .map(|r| (r.files_transferred, r.total_bytes))
                .unwrap_or((0, 0));
            if forward_terminal_transition(&self.state, &job, &job.status, files, bytes).await
                == BarbicanSync::Settled
            {
                mark_barbican_synced(&self.state, &job.job_id).await;
            }
        }
        Ok(())
    }
}

/// A success recovered without a callback: counts from the last progress
/// report, if any.
fn recovered_success(job: &JobDB) -> Outcome {
    let (files, bytes) = job
        .progress
        .as_ref()
        .map(|p| (p.processed_files, p.processed_bytes))
        .unwrap_or((0, 0));
    Outcome::completed(files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_status_to_string() {
        assert_eq!(
            JobStatusPoller::status_to_string(JobStatus::Queued),
            "queued"
        );
        assert_eq!(
            JobStatusPoller::status_to_string(JobStatus::Running),
            "running"
        );
        assert_eq!(
            JobStatusPoller::status_to_string(JobStatus::Completed),
            "completed"
        );
        assert_eq!(
            JobStatusPoller::status_to_string(JobStatus::Failed),
            "failed"
        );
        assert_eq!(
            JobStatusPoller::status_to_string(JobStatus::Cancelling),
            "cancelling"
        );
        assert_eq!(
            JobStatusPoller::status_to_string(JobStatus::Cancelled),
            "cancelled"
        );
        assert_eq!(
            JobStatusPoller::status_to_string(JobStatus::TimedOut),
            "timed_out"
        );
    }
}
