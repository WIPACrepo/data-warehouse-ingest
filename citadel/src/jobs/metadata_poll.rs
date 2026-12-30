//! Metadata bail-out check for publish transfers.
//!
//! While a publish runs, `citadel-job` reports progress to Citadel every
//! `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` (`POST /api/v1/job/progress`).
//! For each report, **Citadel** re-reads the inbox from the shared MongoDB
//! collection and tells the job to stop (`stop: true` in the response) if
//! the inbox has left `publishing` (for example, an operator marked it
//! failed).
//!
//! # Why Citadel and not the job
//!
//! Job pods process untrusted content, so they hold no database credential:
//! with one, a compromised pod could write `jobs` and `callback_nonces`
//! directly and bypass callback authentication. Citadel's HTTP API is their
//! only coordination channel.
//!
//! # Why "not found" does not cancel
//!
//! - The inbox is looked up by [`ObjectId`] (stored ids are `ObjectId`s, so a
//!   string would never match);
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
             The job continues"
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
