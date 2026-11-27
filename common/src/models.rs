use mongodb::bson::oid::ObjectId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum InboxStatus {
    Active,
    Creating,
    Ready,
    Publishing,
    Published,
    Failed,
    Deleting,
    Deleted,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InboxDB {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub name: String,
    /// Declared size in bytes; a publish may write at most this plus
    /// Citadel's tolerance (and never more than its global cap). `0` means
    /// not declared.
    #[serde(default)]
    pub size: u64,
    pub status: InboxStatus,
    /// The destination (a warehouse area) the inbox publishes into; always
    /// set (Barbican stores the default when the request names none).
    /// `warehouse_path` is unique and nesting-checked within it.
    pub destination: String,
    pub warehouse_path: String,
    /// The user who owns the inbox (set from the creator's token; never
    /// from the request body). Barbican restricts access to the owner and
    /// `admin`; Citadel makes the inbox directory owned by `uid:gid`.
    pub owner: InboxOwner,
    #[serde(default)]
    pub inbox_path: Option<String>,
    #[serde(default)]
    pub lifetime: Option<u64>,
    #[serde(default)]
    pub archive_enabled: bool,
    #[serde(default)]
    pub archive_sites: Vec<String>,
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub current_job_id: Option<String>,
    #[serde(default)]
    pub progress: Option<InboxProgress>,
    #[serde(default)]
    pub error: Option<InboxError>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Owner of an inbox: the user's login name and POSIX ids.
///
/// `username` is the token's `preferred_username` and is what access checks
/// compare. `uid`/`gid` come from configurable token claims and are the ids
/// the inbox directory is owned by on the shared storage.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct InboxOwner {
    pub username: String,
    pub uid: u32,
    pub gid: u32,
}

/// Progress tracking for inbox operations
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InboxProgress {
    pub phase: String,
    #[serde(default)]
    pub total_files: u64,
    #[serde(default)]
    pub processed_files: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub transferred_bytes: u64,
    #[serde(default)]
    pub deleted_bytes: u64,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Error information for failed operations
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InboxError {
    pub code: String,
    pub message: String,
    pub job_id: String,
    pub occurred_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CreateInbox {
    pub name: String,
    /// Declared size in bytes (see `InboxDB::size`); `0` = not declared.
    pub size: u64,
    /// Destination to publish into; absent: Barbican's default destination.
    #[serde(default)]
    pub destination: Option<String>,
    pub warehouse_path: String,
    #[serde(default)]
    pub lifetime: Option<u64>,
    #[serde(default)]
    pub archive_enabled: bool,
    #[serde(default)]
    pub archive_sites: Vec<String>,
}
