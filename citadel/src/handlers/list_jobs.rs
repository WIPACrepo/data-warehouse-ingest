//! List jobs handler

use axum::{
    Json,
    extract::{Extension, Query, State},
    http::StatusCode,
};
use futures::stream::TryStreamExt;
use mongodb::bson::doc;
use serde::{Deserialize, Serialize};

use crate::AppState;
use common::Claims;

use crate::db::jobs_collection;
use crate::error::{AppError, Result};
use crate::jobs::types::JobType;

#[derive(Debug, Deserialize)]
pub struct ListJobsParams {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub inbox_id: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: u64,
}

fn default_limit() -> u64 {
    100
}

/// Largest page; larger `limit` values are clamped (as Barbican's lists).
pub const MAX_LIMIT: u64 = 1000;

#[derive(Debug, Serialize)]
pub struct JobSummary {
    pub job_id: String,
    pub inbox_id: String,
    pub job_type: String,
    pub status: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize)]
pub struct ListJobsResponse {
    pub jobs: Vec<JobSummary>,
}

/// Job status values as stored and returned (`JobStatus`, snake_case).
pub const JOB_STATUSES: [&str; 7] = [
    "queued",
    "running",
    "completed",
    "failed",
    "cancelling",
    "cancelled",
    "timed_out",
];

pub async fn list_jobs(
    State(app_state): State<AppState>,
    // Unused, but required: without the auth layer this extractor fails
    // (500) instead of serving the request unauthenticated.
    Extension(_claims): Extension<Claims>,
    Query(params): Query<ListJobsParams>,
) -> Result<(StatusCode, Json<ListJobsResponse>)> {
    // Roles are checked by the router (`create_app`).
    let jobs_coll = jobs_collection(&app_state.db_client, &app_state.config);

    // Build query filter
    let mut filter = doc! {};

    if let Some(status) = params.status {
        // An unknown status would silently match nothing.
        let status = status.trim().to_lowercase();
        if !JOB_STATUSES.contains(&status.as_str()) {
            return Err(AppError::ValidationError(format!(
                "unknown job status '{status}' (expected one of: {})",
                JOB_STATUSES.join(", ")
            )));
        }
        filter.insert("status", status);
    }

    if let Some(inbox_id) = params.inbox_id {
        // An unparsable id is an error: ignoring it would list every job.
        let object_id = mongodb::bson::oid::ObjectId::parse_str(&inbox_id)
            .map_err(|_| AppError::ValidationError(format!("invalid inbox_id '{inbox_id}'")))?;
        filter.insert("inbox_id", object_id);
    }

    // MongoDB reads a limit of 0 as "no limit" (the whole collection).
    if params.limit == 0 {
        return Err(AppError::ValidationError(
            "limit must be at least 1".to_string(),
        ));
    }
    let options = mongodb::options::FindOptions::builder()
        .limit(params.limit.min(MAX_LIMIT) as i64)
        .sort(doc! { "created_at": -1 })
        .build();

    let mut cursor = jobs_coll
        .find(filter)
        .with_options(options)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to query jobs: {}", e)))?;

    let mut jobs = Vec::new();
    while let Some(job) = cursor
        .try_next()
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to iterate cursor: {}", e)))?
    {
        let job_type_str = match &job.job_type {
            JobType::PublishInbox { .. } => "publish",
            JobType::DeleteInbox { .. } => "delete",
        };
        jobs.push(JobSummary {
            job_id: job.job_id,
            inbox_id: job.inbox_id.to_string(),
            job_type: job_type_str.to_string(),
            // `timed_out`, as stored and documented (`{:?}` gave `timedout`).
            status: crate::jobs::finish::status_str(&job.status).to_string(),
            created_at: job.created_at,
        });
    }

    Ok((StatusCode::OK, Json(ListJobsResponse { jobs })))
}
