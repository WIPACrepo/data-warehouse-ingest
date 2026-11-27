//! Job pod volumes from an operator file (`CITADEL_KUBE_JOB_VOLUMES_FILE`,
//! architecture decision 27).
//!
//! The shared filesystem reaches containers in different ways per cluster
//! (`hostPath` of a host-mounted Ceph, NFS, PVCs, CSI), so the operator
//! describes the volumes in Kubernetes' own schema and Citadel adds them to
//! every job pod:
//!
//! ```json
//! {
//!   "inbox":     { "hostPath": { "path": "/data/inboxes", "type": "Directory" } },
//!   "protected": { "nfs": { "server": "nfs.example.org", "path": "/warehouse" } },
//!   "link_sources": [
//!     { "mount_path": "/data/user", "source": { "hostPath": { "path": "/data/user" } } }
//!   ]
//! }
//! ```
//!
//! - `inbox` is mounted at `CITADEL_INBOX_BASE_PATH` (main and init
//!   container), `protected` at `CITADEL_PROTECTED_BASE_PATH` (main only).
//! - Each `link_sources` entry is mounted **read-only** at `mount_path` in
//!   the main container; these paths are the allowed roots for symlinks that
//!   point outside an inbox (decision 27).
//! - Every source is a Kubernetes volume source **without** `name` (Citadel
//!   names them), and must be one of [`ALLOWED_SOURCES`]: storage only. A
//!   Secret, ConfigMap or projected volume as a link source would let users
//!   publish its content through a symlink.
//!
//! Only the security-relevant parts are validated here; Kubernetes validates
//! the rest of each source when the Job is created.

use std::path::{Path, PathBuf};

use k8s_openapi::api::core::v1::Volume;
use serde::Deserialize;

/// Volume source types accepted in the file.
pub const ALLOWED_SOURCES: [&str; 5] =
    ["hostPath", "nfs", "persistentVolumeClaim", "cephfs", "csi"];

/// Name of the inbox volume in job pods.
pub const INBOX_VOLUME: &str = "inboxes";
/// Name of the warehouse volume in job pods.
pub const PROTECTED_VOLUME: &str = "protected";

/// A read-only volume users may link into.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkSource {
    pub mount_path: PathBuf,
    pub volume: Volume,
}

/// The parsed file.
#[derive(Debug, Clone, PartialEq)]
pub struct JobVolumes {
    pub inbox: Volume,
    pub protected: Volume,
    pub link_sources: Vec<LinkSource>,
}

impl JobVolumes {
    /// The mount paths of the link sources: the allowed external-symlink
    /// roots.
    pub fn link_roots(&self) -> Vec<PathBuf> {
        self.link_sources
            .iter()
            .map(|l| l.mount_path.clone())
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    inbox: serde_json::Value,
    protected: serde_json::Value,
    #[serde(default)]
    link_sources: Vec<RawLinkSource>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLinkSource {
    mount_path: String,
    source: serde_json::Value,
}

/// A named [`Volume`] from a volume source object (`what` names it in
/// errors).
fn volume(name: &str, source: serde_json::Value, what: &str) -> Result<Volume, String> {
    let serde_json::Value::Object(mut map) = source else {
        return Err(format!("{what}: must be a volume source object"));
    };
    if map.contains_key("name") {
        return Err(format!(
            "{what}: must not set 'name' (Citadel names volumes)"
        ));
    }
    let keys: Vec<&String> = map.keys().collect();
    match keys.as_slice() {
        [key] if ALLOWED_SOURCES.contains(&key.as_str()) => {}
        [key] => {
            return Err(format!(
                "{what}: volume type '{key}' is not allowed (allowed: {})",
                ALLOWED_SOURCES.join(", ")
            ));
        }
        _ => {
            return Err(format!(
                "{what}: must have exactly one volume type (allowed: {})",
                ALLOWED_SOURCES.join(", ")
            ));
        }
    }
    map.insert(
        "name".to_string(),
        serde_json::Value::String(name.to_string()),
    );
    serde_json::from_value(serde_json::Value::Object(map)).map_err(|e| format!("{what}: {e}"))
}

/// Parse the file's text. Link-source mount paths are checked here only for
/// form (absolute, plain, no duplicates); their overlap with Citadel's own
/// paths is checked with the rest of the configuration
/// (`CitadelConfig::validate_external_roots`).
pub fn parse(text: &str) -> Result<JobVolumes, String> {
    let raw: RawFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let inbox = volume(INBOX_VOLUME, raw.inbox, "inbox")?;
    let protected = volume(PROTECTED_VOLUME, raw.protected, "protected")?;
    let mut link_sources: Vec<LinkSource> = Vec::new();
    for (i, raw) in raw.link_sources.into_iter().enumerate() {
        let what = format!("link_sources[{i}]");
        let mount_path = PathBuf::from(&raw.mount_path);
        crate::config::check_plain_absolute(&mount_path)
            .map_err(|e| format!("{what}.mount_path: {e}"))?;
        if link_sources.iter().any(|l| l.mount_path == mount_path) {
            return Err(format!("{what}.mount_path: duplicate {:?}", raw.mount_path));
        }
        let volume = volume(&format!("link-source-{i}"), raw.source, &what)?;
        link_sources.push(LinkSource { mount_path, volume });
    }
    Ok(JobVolumes {
        inbox,
        protected,
        link_sources,
    })
}

/// Read and parse the file at `path`.
pub fn load(path: &Path) -> Result<JobVolumes, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path:?}: {e}"))?;
    parse(&text).map_err(|e| format!("{path:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{
        "inbox": { "hostPath": { "path": "/data/inboxes", "type": "Directory" } },
        "protected": { "nfs": { "server": "nfs.example.org", "path": "/warehouse" } },
        "link_sources": [
            { "mount_path": "/data/user", "source": { "hostPath": { "path": "/data/user" } } },
            { "mount_path": "/data/sim", "source": { "persistentVolumeClaim": { "claimName": "sim" } } }
        ]
    }"#;

    #[test]
    fn parses_sources_and_names_volumes() {
        let v = parse(GOOD).unwrap();
        assert_eq!(v.inbox.name, "inboxes");
        assert_eq!(v.inbox.host_path.as_ref().unwrap().path, "/data/inboxes");
        assert_eq!(v.protected.name, "protected");
        assert_eq!(v.protected.nfs.as_ref().unwrap().server, "nfs.example.org");
        assert_eq!(v.link_sources[1].volume.name, "link-source-1");
        assert_eq!(
            v.link_roots(),
            vec![PathBuf::from("/data/user"), PathBuf::from("/data/sim")]
        );
        // Link sources are optional.
        let minimal = r#"{ "inbox": { "hostPath": { "path": "/a" } },
                           "protected": { "hostPath": { "path": "/b" } } }"#;
        assert!(parse(minimal).unwrap().link_sources.is_empty());
    }

    /// Secrets and other non-storage volumes would leak their content
    /// through a symlink; names, several types and unknown keys are refused.
    #[test]
    fn refuses_unsafe_or_malformed_sources() {
        let with = |link: &str| {
            format!(
                r#"{{ "inbox": {{ "hostPath": {{ "path": "/a" }} }},
                     "protected": {{ "hostPath": {{ "path": "/b" }} }},
                     "link_sources": [ {link} ] }}"#
            )
        };
        for (link, expect) in [
            (
                r#"{ "mount_path": "/x", "source": { "secret": { "secretName": "s" } } }"#,
                "not allowed",
            ),
            (
                r#"{ "mount_path": "/x", "source": { "configMap": { "name": "c" } } }"#,
                "not allowed",
            ),
            (
                r#"{ "mount_path": "/x", "source": { "name": "n", "hostPath": { "path": "/x" } } }"#,
                "name",
            ),
            (
                r#"{ "mount_path": "/x", "source": { "hostPath": { "path": "/x" }, "nfs": { "server": "s", "path": "/" } } }"#,
                "exactly one",
            ),
            (
                r#"{ "mount_path": "rel", "source": { "hostPath": { "path": "/x" } } }"#,
                "absolute",
            ),
            (
                r#"{ "mount_path": "/x/../y", "source": { "hostPath": { "path": "/x" } } }"#,
                "plain",
            ),
            (
                r#"{ "mount_path": "/x", "source": { "hostPath": { "path": "/x" } }, "readOnly": false }"#,
                "unknown field",
            ),
        ] {
            let err = parse(&with(link)).unwrap_err();
            assert!(err.contains(expect), "{link}: {err}");
        }
        let dup = with(
            r#"{ "mount_path": "/x", "source": { "hostPath": { "path": "/x" } } },
               { "mount_path": "/x", "source": { "hostPath": { "path": "/y" } } }"#,
        );
        assert!(parse(&dup).unwrap_err().contains("duplicate"));
        assert!(parse(r#"{ "inbox": { "hostPath": { "path": "/a" } } }"#).is_err());
    }
}
