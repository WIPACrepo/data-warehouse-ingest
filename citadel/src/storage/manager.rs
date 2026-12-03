//! Storage manager for inbox operations

use crate::config::{CitadelConfig, InboxOwnership};
use crate::error::{AppError, Result};
use common::InboxOwner;
use mongodb::bson::oid::ObjectId;
use std::path::{Path, PathBuf};
use tracing::info;

/// Storage manager for file operations
pub struct StorageManager {
    inbox_base: PathBuf,
    config: CitadelConfig,
}

impl StorageManager {
    pub fn new(config: &CitadelConfig) -> Self {
        Self {
            inbox_base: config.inbox_base_path.clone(),
            config: config.clone(),
        }
    }

    /// Create the inbox directory `{inbox_base}/{id}` for `owner`.
    ///
    /// Citadel creates it (mode `0700`, owned by the service account); with
    /// ownership enforced (DESIGN_GOALS F11) the setuid helper
    /// `citadel-mkinbox` then chowns it to `owner.uid:gid`
    /// (`storage::mkinbox`). Idempotent: an existing directory is reused,
    /// and the helper accepts one already given to the owner, so a retried
    /// create works.
    pub async fn create_inbox(&self, inbox_id: &ObjectId, owner: &InboxOwner) -> Result<PathBuf> {
        let inbox_path = self.inbox_base.join(inbox_id.to_hex());

        tokio::fs::create_dir_all(&self.inbox_base)
            .await
            .map_err(|e| AppError::StorageError(format!("Failed to create inbox base: {}", e)))?;
        let mut builder = tokio::fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&inbox_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(AppError::StorageError(format!(
                    "Failed to create inbox: {}",
                    e
                )));
            }
        }

        if self.config.inbox_ownership == InboxOwnership::Enforce {
            self.give_to_owner(inbox_id, owner).await?;
        }

        info!("Created inbox directory: {:?}", inbox_path);
        Ok(inbox_path)
    }

    /// Run `citadel-mkinbox <id> <uid> <gid>` (no environment, 30 s limit).
    async fn give_to_owner(&self, inbox_id: &ObjectId, owner: &InboxOwner) -> Result<()> {
        let output = tokio::process::Command::new(&self.config.mkinbox_path)
            .arg(inbox_id.to_hex())
            .arg(owner.uid.to_string())
            .arg(owner.gid.to_string())
            .env_clear()
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(std::time::Duration::from_secs(30), output)
            .await
            .map_err(|_| AppError::StorageError("citadel-mkinbox timed out".to_string()))?
            .map_err(|e| {
                AppError::StorageError(format!("Cannot run {:?}: {}", self.config.mkinbox_path, e))
            })?;
        if !output.status.success() {
            return Err(AppError::StorageError(format!(
                "Failed to give inbox {} to {} ({}:{}): {} {}",
                inbox_id.to_hex(),
                owner.username,
                owner.uid,
                owner.gid,
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    /// Delete inbox directory after successful transfer
    pub async fn delete_inbox(&self, inbox_id: &ObjectId) -> Result<()> {
        let inbox_path = self.inbox_base.join(inbox_id.to_hex());

        tokio::fs::remove_dir_all(&inbox_path)
            .await
            .map_err(|e| AppError::StorageError(format!("Failed to delete inbox: {}", e)))?;

        info!("Deleted inbox directory: {:?}", inbox_path);
        Ok(())
    }

    /// Validate path to prevent traversal attacks
    pub fn validate_path(&self, base: &Path, requested: &Path) -> Result<PathBuf> {
        let base_canonical = base
            .canonicalize()
            .map_err(|_| AppError::ValidationError("Invalid base path".to_string()))?;

        let full_path = base.join(requested);
        let canonical = if let Ok(c) = full_path.canonicalize() {
            c
        } else {
            // File doesn't exist yet — canonicalize parent, then re-append leaf
            let parent = full_path
                .parent()
                .ok_or(AppError::ValidationError("Invalid base path".to_string()))?;
            let parent_canonical = parent
                .canonicalize()
                .map_err(|_| AppError::Forbidden("Path traversal attempt detected".to_string()))?;
            if !parent_canonical.starts_with(&base_canonical) {
                return Err(AppError::Forbidden(
                    "Path traversal attempt detected".to_string(),
                ));
            }
            // Re-append any remaining leaf components
            let leaf = full_path.strip_prefix(parent).unwrap_or(&full_path);
            parent_canonical.join(leaf)
        };

        if !canonical.starts_with(&base_canonical) {
            return Err(AppError::Forbidden(
                "Path traversal attempt detected".to_string(),
            ));
        }

        Ok(canonical)
    }
}
