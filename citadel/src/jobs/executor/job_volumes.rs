//! Job storage from an operator file (`CITADEL_KUBE_JOB_VOLUMES_FILE`,
//! architecture decision 28).
//!
//! Citadel's own terms are **places**: the inbox base, each **destination**
//! (where publishes land) and each **link source** (where external symlinks
//! may point). A place is a path plus the catalog volumes a job pod needs to
//! reach it. The **volume catalog** says how the shared filesystem reaches
//! containers in this cluster (`hostPath` of a host-mounted Ceph, NFS, PVCs,
//! CSI), in Kubernetes' own schema:
//!
//! ```json
//! {
//!   "volumes": {
//!     "ceph-sim": { "mount_path": "/data/sim",
//!                   "source": { "hostPath": { "path": "/data/sim", "type": "Directory" } } },
//!     "ceph-in":  { "mount_path": "/data/inboxes",
//!                   "source": { "hostPath": { "path": "/data/inboxes", "type": "Directory" } } },
//!     "raw-nfs":  { "mount_path": "/mnt/raw",
//!                   "source": { "nfs": { "server": "nfs.example.org", "path": "/raw" } } }
//!   },
//!   "inbox": { "path": "/data/inboxes", "volumes": ["ceph-in"] },
//!   "destinations": {
//!     "sim": { "path": "/data/sim/warehouse", "volumes": ["ceph-sim"] },
//!     "raw": { "path": "/mnt/raw/warehouse",  "volumes": ["raw-nfs"] }
//!   },
//!   "link_sources": [ { "path": "/data/sim", "volumes": ["ceph-sim"] } ]
//! }
//! ```
//!
//! Which volumes a job pod gets, and how, is [`JobVolumes::mounts_for`].
//!
//! Rules checked here: volume sources are storage types only
//! ([`ALLOWED_SOURCES`]; a Secret as a link source would let users publish
//! it), without `name`, and `hostPath` must set `type: Directory` (a node
//! without the shared filesystem must fail the pod, not hand it an empty
//! local directory); volume names are valid and not the pod's own volume
//! names; mount paths are distinct and not nested; every place's path lies
//! under the mount path of one of its own volumes; every referenced volume
//! exists. The overlap of places with Citadel's other paths is checked with
//! the rest of the configuration (`CitadelConfig::validate_external_roots`,
//! `validate_destinations`). Kubernetes validates the rest of each source.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use k8s_openapi::api::core::v1::Volume;
use serde::Deserialize;

/// Volume source types accepted in the file.
pub const ALLOWED_SOURCES: [&str; 5] =
    ["hostPath", "nfs", "persistentVolumeClaim", "cephfs", "csi"];

/// Volume names the job pod already uses for itself.
const RESERVED_VOLUME_NAMES: [&str; 3] = ["job-key", "tmp", "ownership"];

/// A path plus the catalog volumes that reach it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub path: PathBuf,
    pub volumes: Vec<String>,
}

/// A catalog volume: where it is mounted and the Kubernetes volume (named
/// after its catalog key).
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogVolume {
    pub mount_path: PathBuf,
    pub volume: Volume,
}

/// The parsed file.
#[derive(Debug, Clone, PartialEq)]
pub struct JobVolumes {
    pub volumes: BTreeMap<String, CatalogVolume>,
    pub inbox: Place,
    pub destinations: BTreeMap<String, Place>,
    pub link_sources: Vec<Place>,
}

/// One volume to mount in a job's main container.
#[derive(Debug, Clone, PartialEq)]
pub struct Mount<'a> {
    pub volume: &'a CatalogVolume,
    pub read_only: bool,
}

impl JobVolumes {
    /// The link-source paths: the allowed external-symlink roots.
    pub fn link_roots(&self) -> Vec<PathBuf> {
        self.link_sources.iter().map(|l| l.path.clone()).collect()
    }

    /// The destinations' paths by name.
    pub fn destination_paths(&self) -> BTreeMap<String, PathBuf> {
        self.destinations
            .iter()
            .map(|(name, place)| (name.clone(), place.path.clone()))
            .collect()
    }

    /// The volumes of a job's main container: the inbox's and the
    /// destination's (if any) read-write, the link sources' read-only; a
    /// volume needed both ways is mounted once, read-write. Other
    /// destinations' volumes are not mounted. `None` if `destination` is
    /// unknown.
    pub fn mounts_for(&self, destination: Option<&str>) -> Option<Vec<Mount<'_>>> {
        let mut read_write: Vec<&String> = self.inbox.volumes.iter().collect();
        if let Some(name) = destination {
            read_write.extend(&self.destinations.get(name)?.volumes);
        }
        let mut modes: BTreeMap<&String, bool> = BTreeMap::new();
        for name in self.link_sources.iter().flat_map(|l| &l.volumes) {
            modes.insert(name, true);
        }
        for name in read_write {
            modes.insert(name, false);
        }
        Some(
            modes
                .into_iter()
                .map(|(name, read_only)| Mount {
                    volume: &self.volumes[name],
                    read_only,
                })
                .collect(),
        )
    }

    /// The volumes of the take-over init container: the inbox's only.
    pub fn inbox_mounts(&self) -> Vec<&CatalogVolume> {
        self.inbox
            .volumes
            .iter()
            .map(|name| &self.volumes[name])
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    volumes: BTreeMap<String, RawVolume>,
    inbox: Place,
    destinations: BTreeMap<String, Place>,
    #[serde(default)]
    link_sources: Vec<Place>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVolume {
    mount_path: PathBuf,
    source: serde_json::Value,
}

/// A named [`Volume`] from a volume source object.
fn volume(name: &str, source: serde_json::Value) -> Result<Volume, String> {
    let what = format!("volumes.{name}");
    let serde_json::Value::Object(mut map) = source else {
        return Err(format!("{what}.source: must be a volume source object"));
    };
    if map.contains_key("name") {
        return Err(format!(
            "{what}.source: must not set 'name' (the catalog key names it)"
        ));
    }
    let keys: Vec<&String> = map.keys().collect();
    match keys.as_slice() {
        [key] if ALLOWED_SOURCES.contains(&key.as_str()) => {}
        [key] => {
            return Err(format!(
                "{what}.source: volume type '{key}' is not allowed (allowed: {})",
                ALLOWED_SOURCES.join(", ")
            ));
        }
        _ => {
            return Err(format!(
                "{what}.source: must have exactly one volume type (allowed: {})",
                ALLOWED_SOURCES.join(", ")
            ));
        }
    }
    if let Some(host) = map.get("hostPath")
        && host.get("type").and_then(|t| t.as_str()) != Some("Directory")
    {
        return Err(format!(
            "{what}.source: hostPath must set \"type\": \"Directory\" (a node without the \
             directory must fail the pod, not get an empty local one)"
        ));
    }
    map.insert(
        "name".to_string(),
        serde_json::Value::String(name.to_string()),
    );
    serde_json::from_value(serde_json::Value::Object(map)).map_err(|e| format!("{what}: {e}"))
}

/// Check a place: plain absolute path, known volumes, path under one of
/// them.
fn check_place(
    what: &str,
    place: &Place,
    volumes: &BTreeMap<String, CatalogVolume>,
) -> Result<(), String> {
    crate::config::check_plain_absolute(&place.path).map_err(|e| format!("{what}.path: {e}"))?;
    if place.volumes.is_empty() {
        return Err(format!("{what}.volumes: must name at least one volume"));
    }
    let mut covered = false;
    for name in &place.volumes {
        let volume = volumes
            .get(name)
            .ok_or_else(|| format!("{what}.volumes: unknown volume '{name}'"))?;
        covered |= place.path.starts_with(&volume.mount_path);
    }
    if !covered {
        return Err(format!(
            "{what}.path: {:?} is not under the mount path of any of its volumes",
            place.path
        ));
    }
    Ok(())
}

/// Parse and check the file's text (module docs).
pub fn parse(text: &str) -> Result<JobVolumes, String> {
    let raw: RawFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let mut volumes = BTreeMap::new();
    for (name, raw) in raw.volumes {
        common::warehouse::check_destination_name(&name).map_err(|_| {
            format!("volume name '{name}' must be 1-63 characters of a-z, 0-9 and '-'")
        })?;
        if RESERVED_VOLUME_NAMES.contains(&name.as_str()) {
            return Err(format!("volume name '{name}' is reserved"));
        }
        crate::config::check_plain_absolute(&raw.mount_path)
            .map_err(|e| format!("volumes.{name}.mount_path: {e}"))?;
        let volume = volume(&name, raw.source)?;
        volumes.insert(
            name,
            CatalogVolume {
                mount_path: raw.mount_path,
                volume,
            },
        );
    }
    let mounts: Vec<(&String, &PathBuf)> =
        volumes.iter().map(|(n, v)| (n, &v.mount_path)).collect();
    for (i, (a, pa)) in mounts.iter().enumerate() {
        for (b, pb) in &mounts[i + 1..] {
            if pa.starts_with(pb) || pb.starts_with(pa) {
                return Err(format!(
                    "volumes '{a}' and '{b}': mount paths must not be equal or nested"
                ));
            }
        }
    }
    check_place("inbox", &raw.inbox, &volumes)?;
    if raw.destinations.is_empty() {
        return Err("destinations: must name at least one destination".to_string());
    }
    for (name, place) in &raw.destinations {
        common::warehouse::check_destination_name(name)
            .map_err(|e| format!("destinations: {e}"))?;
        check_place(&format!("destinations.{name}"), place, &volumes)?;
    }
    for (i, place) in raw.link_sources.iter().enumerate() {
        check_place(&format!("link_sources[{i}]"), place, &volumes)?;
    }
    Ok(JobVolumes {
        volumes,
        inbox: raw.inbox,
        destinations: raw.destinations,
        link_sources: raw.link_sources,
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

    pub(crate) const GOOD: &str = r#"{
        "volumes": {
            "ceph-sim":  { "mount_path": "/data/sim",
                           "source": { "hostPath": { "path": "/data/sim", "type": "Directory" } } },
            "ceph-user": { "mount_path": "/data/user",
                           "source": { "hostPath": { "path": "/data/user", "type": "Directory" } } },
            "ceph-in":   { "mount_path": "/data/inboxes",
                           "source": { "hostPath": { "path": "/data/inboxes", "type": "Directory" } } },
            "raw-nfs":   { "mount_path": "/mnt/raw",
                           "source": { "nfs": { "server": "nfs.example.org", "path": "/raw" } } }
        },
        "inbox": { "path": "/data/inboxes", "volumes": ["ceph-in"] },
        "destinations": {
            "sim": { "path": "/data/sim/warehouse", "volumes": ["ceph-sim"] },
            "raw": { "path": "/mnt/raw/warehouse",  "volumes": ["raw-nfs"] }
        },
        "link_sources": [
            { "path": "/data/user", "volumes": ["ceph-user"] },
            { "path": "/data/sim",  "volumes": ["ceph-sim"] }
        ]
    }"#;

    fn modes(v: &JobVolumes, dest: Option<&str>) -> Vec<(String, bool)> {
        v.mounts_for(dest)
            .unwrap()
            .into_iter()
            .map(|m| (m.volume.volume.name.clone(), m.read_only))
            .collect()
    }

    #[test]
    fn parses_places_and_volumes() {
        let v = parse(GOOD).unwrap();
        assert_eq!(v.volumes["ceph-sim"].volume.name, "ceph-sim");
        assert_eq!(
            v.volumes["raw-nfs"].volume.nfs.as_ref().unwrap().server,
            "nfs.example.org"
        );
        assert_eq!(
            v.destination_paths()["raw"],
            PathBuf::from("/mnt/raw/warehouse")
        );
        assert_eq!(
            v.link_roots(),
            vec![PathBuf::from("/data/user"), PathBuf::from("/data/sim")]
        );
    }

    /// Own destination and inbox read-write; link-only volumes read-only; a
    /// volume both a link source and the destination is mounted once,
    /// read-write; other destinations are absent.
    #[test]
    fn mount_rule() {
        let v = parse(GOOD).unwrap();
        assert_eq!(
            modes(&v, Some("sim")),
            vec![
                ("ceph-in".into(), false),
                ("ceph-sim".into(), false),
                ("ceph-user".into(), true),
            ]
        );
        assert_eq!(
            modes(&v, Some("raw")),
            vec![
                ("ceph-in".into(), false),
                ("ceph-sim".into(), true),
                ("ceph-user".into(), true),
                ("raw-nfs".into(), false),
            ]
        );
        // A delete job has no destination.
        assert!(!modes(&v, None).iter().any(|(n, _)| n == "raw-nfs"));
        assert!(v.mounts_for(Some("nope")).is_none());
        assert_eq!(v.inbox_mounts().len(), 1);
    }

    #[test]
    fn refuses_bad_files() {
        let replace = |from: &str, to: &str| {
            assert!(GOOD.contains(from), "{from}");
            GOOD.replacen(from, to, 1)
        };
        for (text, expect) in [
            (replace(r#", "type": "Directory""#, ""), "Directory"),
            (replace(r#"{ "nfs": {"#, r#"{ "secret": {"#), "not allowed"),
            (
                replace(r#""volumes": ["raw-nfs"]"#, r#""volumes": ["nope"]"#),
                "unknown volume",
            ),
            (
                replace(r#""/mnt/raw/warehouse""#, r#""/elsewhere/warehouse""#),
                "not under",
            ),
            (
                replace(
                    r#""mount_path": "/data/user""#,
                    r#""mount_path": "/data/sim/user""#,
                ),
                "nested",
            ),
            (replace(r#""ceph-user": {"#, r#""tmp": {"#), "reserved"),
            (
                replace(r#""sim": { "path""#, r#""Sim": { "path""#),
                "destinations",
            ),
            (
                replace(r#""inbox": { "path""#, r#""bogus": 1, "inbox": { "path""#),
                "unknown field",
            ),
        ] {
            let err = parse(&text).unwrap_err();
            assert!(err.contains(expect), "{expect}: {err}");
        }
    }
}
