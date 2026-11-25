//! Unit tests for `handlers::job_start` helpers (no MongoDB needed). The
//! full start sequence is covered by `tests/compensation.rs`
//! (`integration-tests`).

use crate::error::AppError;
use crate::handlers::job_start::{is_definite_rejection, run_detached};

/// Errors that prove `*/start` did not commit: Barbican's 404/409/422, or
/// nothing was sent (breaker open / no token).
#[test]
fn test_definite_rejections() {
    for e in [
        AppError::InboxNotFound("x".into()),
        AppError::Conflict("x".into()),
        AppError::InvalidStateTransition("x".into()),
        AppError::ServiceUnavailable("breaker open".into()),
    ] {
        assert!(is_definite_rejection(&e), "{e:?}");
    }
}

/// Anything that might have reached Barbican and committed is ambiguous.
#[test]
fn test_ambiguous_failures() {
    for e in [
        AppError::BadGateway("timeout".into()),
        AppError::InternalError("x".into()),
        AppError::DatabaseError("x".into()),
    ] {
        assert!(!is_definite_rejection(&e), "{e:?}");
    }
}

/// The detached task finishes even when the caller's future is dropped
/// (client disconnect, D-B1.3).
#[tokio::test]
async fn test_run_detached_survives_caller_drop() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let caller = tokio::spawn(run_detached(async move {
        started_tx.send(()).ok();
        // Wait until the caller has been aborted, then finish the work.
        gate_rx.await.ok();
        tx.send(()).ok();
        Ok::<_, AppError>(())
    }));
    // Once the work is running, simulate hyper dropping the handler future.
    started_rx.await.unwrap();
    caller.abort();
    let _ = caller.await;
    gate_tx.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .expect("detached work must still complete")
        .unwrap();
}

/// A panic inside the detached task becomes `500 InternalError`.
#[tokio::test]
async fn test_run_detached_maps_panic() {
    let err = run_detached(async { panic!("boom") as Result<(), AppError> })
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::InternalError(_)), "{err:?}");
}

/// B11: a queued job is stuck once it is STALE_QUEUED_AFTER_SECS old.
#[test]
fn test_is_stale_queued_threshold() {
    use crate::handlers::job_start::{STALE_QUEUED_AFTER_SECS, is_stale_queued};
    let now = chrono::Utc::now();
    let ago = |secs| now - chrono::Duration::seconds(secs);
    assert!(!is_stale_queued(now, now));
    assert!(!is_stale_queued(ago(STALE_QUEUED_AFTER_SECS - 1), now));
    assert!(is_stale_queued(ago(STALE_QUEUED_AFTER_SECS), now));
}
