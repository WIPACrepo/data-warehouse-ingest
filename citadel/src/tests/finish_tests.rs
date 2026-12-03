//! Outcome evidence and Barbican sync classification.

use crate::config::CitadelConfig;
use crate::error::AppError;
use crate::jobs::finish::{BarbicanSync, barbican_sync, storage_shows_success};
use crate::jobs::types::JobType;
use crate::models::JobDB;
use mongodb::bson::oid::ObjectId;

struct Dirs {
    _root: tempfile::TempDir,
    config: CitadelConfig,
    inbox_id: ObjectId,
}

impl Dirs {
    fn new(atomic: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut config = CitadelConfig {
            inbox_base_path: root.path().join("inboxes"),
            destinations: [("warehouse".to_string(), root.path().join("protected"))].into(),
            ..CitadelConfig::default()
        };
        config.inbox.atomic_transfer = atomic;
        std::fs::create_dir_all(&config.inbox_base_path).unwrap();
        std::fs::create_dir_all(&config.destinations["warehouse"]).unwrap();
        Self {
            _root: root,
            config,
            inbox_id: ObjectId::new(),
        }
    }
    fn inbox(&self) -> std::path::PathBuf {
        self.config.inbox_base_path.join(self.inbox_id.to_hex())
    }
    fn destination(&self) -> std::path::PathBuf {
        self.config.destinations["warehouse"].join("exp/run1")
    }
    fn publish(&self, warehouse_path: &str) -> JobDB {
        JobDB::new(
            "j".into(),
            self.inbox_id,
            JobType::PublishInbox {
                inbox_id: self.inbox_id,
                notify_catalog: false,
                notify_lta: false,
                warehouse_path: warehouse_path.into(),
                owner_uid: Some(5000),
                declared_size: None,
                destination: "warehouse".to_string(),
            },
            "mock",
        )
    }
    fn delete(&self) -> JobDB {
        JobDB::new(
            "j".into(),
            self.inbox_id,
            JobType::DeleteInbox {
                inbox_id: self.inbox_id,
                owner_uid: Some(5000),
            },
            "mock",
        )
    }
}

/// Atomic publish: the destination appears only at commit.
#[tokio::test]
async fn test_atomic_publish_evidence_is_the_destination() {
    let d = Dirs::new(true);
    std::fs::create_dir_all(d.inbox()).unwrap();
    std::fs::write(d.inbox().join("f"), "x").unwrap();
    assert!(!storage_shows_success(&d.config, &d.publish("/exp/run1")).await);

    std::fs::create_dir_all(d.destination()).unwrap();
    assert!(storage_shows_success(&d.config, &d.publish("/exp/run1")).await);
}

/// Non-atomic publish copies in place: the inbox must also be empty or gone.
#[tokio::test]
async fn test_non_atomic_publish_also_needs_empty_inbox() {
    let d = Dirs::new(false);
    std::fs::create_dir_all(d.destination()).unwrap();
    std::fs::create_dir_all(d.inbox()).unwrap();
    std::fs::write(d.inbox().join("f"), "x").unwrap();
    assert!(!storage_shows_success(&d.config, &d.publish("/exp/run1")).await);

    std::fs::remove_file(d.inbox().join("f")).unwrap();
    assert!(storage_shows_success(&d.config, &d.publish("/exp/run1")).await);
    std::fs::remove_dir(d.inbox()).unwrap();
    assert!(storage_shows_success(&d.config, &d.publish("/exp/run1")).await);
}

/// An unusable stored path never counts as success.
#[tokio::test]
async fn test_unusable_warehouse_path_is_not_success() {
    let d = Dirs::new(true);
    assert!(!storage_shows_success(&d.config, &d.publish("../escape")).await);
}

/// Delete: success means the inbox directory is gone.
#[tokio::test]
async fn test_delete_evidence_is_the_missing_inbox() {
    let d = Dirs::new(true);
    std::fs::create_dir_all(d.inbox()).unwrap();
    assert!(!storage_shows_success(&d.config, &d.delete()).await);
    std::fs::remove_dir(d.inbox()).unwrap();
    assert!(storage_shows_success(&d.config, &d.delete()).await);
}

/// Accepted, or definitely rejected (nothing to heal) → settled; transport
/// errors, 5xx and an open breaker → retry.
#[test]
fn test_barbican_sync_classification() {
    let settled: [crate::error::Result<()>; 4] = [
        Ok(()),
        Err(AppError::InboxNotFound("x".into())),
        Err(AppError::Conflict("x".into())),
        Err(AppError::InvalidStateTransition("x".into())),
    ];
    for r in &settled {
        assert_eq!(barbican_sync(r), BarbicanSync::Settled, "{r:?}");
    }
    let retry: [crate::error::Result<()>; 2] = [
        Err(AppError::BadGateway("x".into())),
        Err(AppError::ServiceUnavailable("x".into())),
    ];
    for r in &retry {
        assert_eq!(barbican_sync(r), BarbicanSync::Retry, "{r:?}");
    }
}
