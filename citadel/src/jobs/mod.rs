//! Job queue and execution system
//!
//! Job types/status live in [`types`]; execution backends live in [`executor`];
//! the `citadel-job` metadata bail-out poll lives in [`metadata_poll`]; the
//! single path that ends a job lives in [`finish`]; per-job callback keys
//! and request signatures live in [`job_key`].
//! Queue rate limits are enforced at submission time by the handlers against
//! MongoDB (`count_documents` of in-flight jobs) — see
//! `handlers/{publish_inbox,delete_inbox}.rs`. There is no in-process queue or
//! processor module.

pub mod executor;
pub mod finish;
pub mod job_key;
pub mod metadata_poll;
pub mod types;
