//! `citadel-job` metadata bail-out decisions (REVIEW.md rev. 2, B4).
//! The MongoDB lookup itself is covered by `tests/integration.rs`.

use crate::jobs::metadata_poll::{PollDecision, PollObservation, decide};
use common::InboxStatus;

#[test]
fn test_publishing_continues() {
    assert_eq!(
        decide(PollObservation::Found(InboxStatus::Publishing)),
        PollDecision::Continue
    );
}

/// Any confirmed status other than `publishing` stops the transfer.
#[test]
fn test_status_change_cancels() {
    for status in [
        InboxStatus::Failed,
        InboxStatus::Ready,
        InboxStatus::Published,
        InboxStatus::Deleting,
    ] {
        assert_eq!(
            decide(PollObservation::Found(status.clone())),
            PollDecision::Cancel(status)
        );
    }
}

/// B4: not found used to cancel every publish. It now warns and continues,
/// and the warning names the settings to check.
#[test]
fn test_not_found_warns_and_continues() {
    match decide(PollObservation::NotFound) {
        PollDecision::Warn(msg) => {
            assert!(msg.contains("CITADEL_MONGODB_INBOX_COLLECTION"), "{msg}")
        }
        other => panic!("expected Warn, got {other:?}"),
    }
}

#[test]
fn test_read_error_warns_and_continues() {
    match decide(PollObservation::Error("connection reset".into())) {
        PollDecision::Warn(msg) => assert!(msg.contains("connection reset"), "{msg}"),
        other => panic!("expected Warn, got {other:?}"),
    }
}
