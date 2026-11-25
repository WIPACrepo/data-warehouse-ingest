//! Metadata bail-out poll for `citadel-job` publish transfers (REVIEW.md
//! rev. 2, B4).
//!
//! While a publish runs, the job pod re-reads its inbox from the shared
//! MongoDB collection every `CITADEL_JOB_METADATA_POLL_INTERVAL_SECS` and
//! stops the transfer if the inbox has left `publishing` (for example, an
//! operator marked it failed).
//!
//! # Why "not found" does not cancel
//!
//! The poll used to query `_id` with the inbox id as a **string**. Stored ids
//! are `ObjectId`s, so the query never matched, and "not found" cancelled
//! every publish within milliseconds. Now:
//!
//! - the id is an [`ObjectId`] (parsed once, when the job loads its config);
//! - only a confirmed status other than `publishing` cancels;
//! - not found and read errors log a warning and keep transferring.
//!
//! A missing inbox is far more likely a misconfiguration (wrong database or
//! collection name) than a real deletion: Barbican does not allow deleting an
//! inbox while it is `publishing`. Cancelling on it would turn a config
//! mistake into failed publishes.

use common::{InboxDB, InboxStatus};
use mongodb::{Collection, bson::doc, bson::oid::ObjectId};

/// What one poll found.
#[derive(Debug, Clone, PartialEq)]
pub enum PollObservation {
    /// The inbox exists and has this status.
    Found(InboxStatus),
    /// No document with this `_id` in the collection.
    NotFound,
    /// The read failed (MongoDB error, or the document did not deserialize).
    Error(String),
}

/// What the job should do after one poll.
#[derive(Debug, Clone, PartialEq)]
pub enum PollDecision {
    /// Keep transferring.
    Continue,
    /// Keep transferring, but log this warning.
    Warn(String),
    /// Stop the transfer: the inbox is no longer `publishing`.
    Cancel(InboxStatus),
}

/// Decide what to do with one observation (pure; see module docs).
pub fn decide(observation: PollObservation) -> PollDecision {
    match observation {
        PollObservation::Found(InboxStatus::Publishing) => PollDecision::Continue,
        PollObservation::Found(status) => PollDecision::Cancel(status),
        PollObservation::NotFound => PollDecision::Warn(
            "inbox not found in the metadata collection; check \
             CITADEL_MONGODB_DATABASE / CITADEL_MONGODB_INBOX_COLLECTION. \
             Continuing the transfer"
                .to_string(),
        ),
        PollObservation::Error(e) => {
            PollDecision::Warn(format!("metadata poll failed: {e}; continuing"))
        }
    }
}

/// Read the inbox's current status by `_id`.
pub async fn observe(coll: &Collection<InboxDB>, inbox_id: &ObjectId) -> PollObservation {
    match coll.find_one(doc! { "_id": inbox_id }).await {
        Ok(Some(inbox)) => PollObservation::Found(inbox.status),
        Ok(None) => PollObservation::NotFound,
        Err(e) => PollObservation::Error(e.to_string()),
    }
}
