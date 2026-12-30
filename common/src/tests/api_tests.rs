//! Contract tests for the Barbican ↔ Citadel wire types (`common::api`).
//!
//! Each test decodes a literal JSON fixture of the wire format and re-encodes
//! it. Changing a field name, type or default breaks these tests, which is the
//! point: the JSON is a contract between two separately deployed services.

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::api::*;

/// Decode `fixture`, check it equals `expected`, and re-encode it to `fixture`.
fn round_trip<T>(fixture: Value, expected: T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let decoded: T = serde_json::from_value(fixture.clone()).expect("fixture must decode");
    assert_eq!(decoded, expected);
    assert_eq!(serde_json::to_value(&decoded).unwrap(), fixture);
}

#[test]
fn error_body() {
    round_trip(
        json!({"error": "invalid_state_transition", "message": "nope"}),
        ErrorBody {
            error: "invalid_state_transition".into(),
            message: "nope".into(),
        },
    );
}

#[test]
fn create_inbox_request() {
    round_trip(
        json!({"destination": "warehouse", "warehouse_path": "/data/exp/x"}),
        CreateInboxRequest {
            destination: "warehouse".to_string(),
            warehouse_path: "/data/exp/x".into(),
        },
    );
}

#[test]
fn create_started_response() {
    round_trip(
        json!({"inbox_id": "abc", "inbox_path": "/inboxes/abc", "status": "ready"}),
        CreateStartedResponse {
            inbox_id: "abc".into(),
            inbox_path: "/inboxes/abc".into(),
            status: "ready".into(),
        },
    );
}

#[test]
fn job_started_response() {
    round_trip(
        json!({
            "job_id": "j1", "inbox_id": "abc", "status": "running",
            "job_type": "publish", "message": "Publish job submitted"
        }),
        JobStartedResponse {
            job_id: "j1".into(),
            inbox_id: "abc".into(),
            status: "running".into(),
            job_type: "publish".into(),
            message: "Publish job submitted".into(),
        },
    );
}

/// A Citadel that predates `message` must still parse (regression test).
#[test]
fn job_started_response_without_message() {
    let decoded: JobStartedResponse = serde_json::from_value(json!({
        "job_id": "j1", "inbox_id": "abc", "status": "running", "job_type": "delete"
    }))
    .unwrap();
    assert_eq!(decoded.message, "");
}

/// The old Barbican-side shape (`{job_id, message}`) is NOT a valid response:
/// this is the mismatch that once made every trigger look failed.
#[test]
fn job_started_response_rejects_old_stub_shape() {
    let res: Result<JobStartedResponse, _> =
        serde_json::from_value(json!({"job_id": "j1", "message": "ok"}));
    assert!(res.is_err());
}

#[test]
fn start_request() {
    round_trip(
        json!({"job_id": "j1"}),
        StartRequest {
            job_id: "j1".into(),
        },
    );
}

#[test]
fn transfer_progress_request() {
    round_trip(
        json!({
            "job_id": "j1", "phase": "copying", "total_files": 3,
            "processed_files": 1, "total_bytes": 300, "transferred_bytes": 100
        }),
        TransferProgressRequest {
            job_id: "j1".into(),
            phase: "copying".into(),
            total_files: 3,
            processed_files: 1,
            total_bytes: 300,
            transferred_bytes: 100,
        },
    );
}

#[test]
fn transfer_progress_request_counters_default_to_zero() {
    let decoded: TransferProgressRequest =
        serde_json::from_value(json!({"job_id": "j1", "phase": "scan"})).unwrap();
    assert_eq!(
        (
            decoded.total_files,
            decoded.processed_files,
            decoded.total_bytes,
            decoded.transferred_bytes
        ),
        (0, 0, 0, 0)
    );
}

#[test]
fn delete_progress_request() {
    round_trip(
        json!({
            "job_id": "j1", "phase": "deleting", "total_files": 0,
            "processed_files": 0, "total_bytes": 300, "deleted_bytes": 200
        }),
        DeleteProgressRequest {
            job_id: "j1".into(),
            phase: "deleting".into(),
            total_files: 0,
            processed_files: 0,
            total_bytes: 300,
            deleted_bytes: 200,
        },
    );
}

#[test]
fn create_complete_request() {
    round_trip(
        json!({"job_id": "j1", "inbox_path": "/inboxes/abc"}),
        CreateCompleteRequest {
            job_id: "j1".into(),
            inbox_path: "/inboxes/abc".into(),
        },
    );
}

#[test]
fn publish_complete_request() {
    round_trip(
        json!({
            "job_id": "j1", "files_transferred": 3, "total_bytes": 300,
            "protected_path": "/protected/abc"
        }),
        PublishCompleteRequest {
            job_id: "j1".into(),
            files_transferred: 3,
            total_bytes: 300,
            protected_path: "/protected/abc".into(),
        },
    );
}

#[test]
fn delete_complete_request() {
    round_trip(
        json!({"job_id": "j1"}),
        DeleteCompleteRequest {
            job_id: "j1".into(),
        },
    );
}

#[test]
fn failure_requests_counters_default_to_zero() {
    // Citadel sends only the three required fields today.
    let minimal = json!({"job_id": "j1", "error_code": "e", "error_message": "m"});
    let c: CreateFailureRequest = serde_json::from_value(minimal.clone()).unwrap();
    assert_eq!((c.total_bytes, c.transferred_bytes), (0, 0));
    let p: PublishFailureRequest = serde_json::from_value(minimal.clone()).unwrap();
    assert_eq!((p.files_transferred, p.total_bytes), (0, 0));
    let d: DeleteFailureRequest = serde_json::from_value(minimal).unwrap();
    assert_eq!((d.total_bytes, d.deleted_bytes), (0, 0));
}

#[test]
fn publish_failure_request() {
    round_trip(
        json!({
            "job_id": "j1", "error_code": "transfer_failed", "error_message": "m",
            "files_transferred": 2, "total_bytes": 200
        }),
        PublishFailureRequest {
            job_id: "j1".into(),
            error_code: "transfer_failed".into(),
            error_message: "m".into(),
            files_transferred: 2,
            total_bytes: 200,
        },
    );
}
