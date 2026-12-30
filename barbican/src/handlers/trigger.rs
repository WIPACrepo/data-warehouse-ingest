//! Synchronous Citadel trigger for publish and delete (DD-5).
//!
//! Barbican does not move the inbox to `Publishing`/`Deleting` itself.
//! Citadel does that by calling Barbican's `publish/start` / `delete/start`
//! while it handles the trigger (DD-4). Barbican waits for Citadel's answer
//! and returns it to the user:
//!
//! - `202` + `job_id`: the job is submitted and the inbox is in progress;
//!   the transfer itself still completes asynchronously (callbacks).
//! - Citadel's `404`/`409`/`422`/`429`/`503`: passed through, and the inbox is
//!   unchanged.
//! - Citadel unreachable or no answer: `502`, the inbox is unchanged by
//!   Barbican. If the request may have been delivered, the outcome is
//!   unknown; only the log says so (5xx messages are generic).
//!
//! The call runs in a spawned task (DD-6): if the user disconnects, hyper
//! drops the handler future, but the trigger still finishes, so Citadel is
//! never cut off halfway through the start sequence.

use common::AppError;
use common::api::JobStartedResponse;

use crate::AppState;
use crate::clients::CitadelError;

/// Which job-backed operation to trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriggerOp {
    Publish,
    Delete,
}

/// Trigger `op` on Citadel for `inbox_id` and wait for the outcome.
///
/// Returns `503 ServiceUnavailable` when there is no Citadel client (it
/// failed to build at startup; `lib.rs` logs why). Without Citadel nothing
/// would ever move the inbox. The message is for the log: it says what
/// happened and where to look, since an operator, not the user, has to fix it.
pub(crate) async fn trigger_job(
    state: &AppState,
    op: TriggerOp,
    inbox_id: &mongodb::bson::oid::ObjectId,
) -> Result<JobStartedResponse, AppError> {
    let citadel = state.citadel_client.clone().ok_or_else(|| {
        AppError::ServiceUnavailable(
            "Publish and delete are unavailable: Barbican has no Citadel client \
             (it failed to initialise at startup; see the Barbican startup log \
             for 'Citadel client could not be created'). The inbox is unchanged."
                .to_string(),
        )
    })?;
    let id_hex = inbox_id.to_hex();

    // Detached so a client disconnect cannot cancel the call halfway.
    let result = tokio::spawn(async move {
        match op {
            TriggerOp::Publish => citadel.trigger_publish(&id_hex).await,
            TriggerOp::Delete => citadel.trigger_delete(&id_hex).await,
        }
    })
    .await
    .map_err(|e| AppError::InternalError(format!("Citadel trigger task failed: {e}")))?;

    match result {
        Ok(resp) => {
            tracing::info!(
                "Citadel {:?} started for inbox {}: job_id={}",
                op,
                inbox_id,
                resp.job_id
            );
            Ok(resp)
        }
        Err(e) => {
            tracing::warn!(
                "Citadel {:?} trigger for inbox {} failed: {}",
                op,
                inbox_id,
                e
            );
            Err(CitadelError::into_app_error(e))
        }
    }
}
