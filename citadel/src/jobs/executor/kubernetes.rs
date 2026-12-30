//! Kubernetes job executor implementation
//!
//! Creates and manages Kubernetes Job resources for file transfer operations.
//! Each job runs the `citadel-job` binary from the `citadel:latest` image.

use std::collections::BTreeMap;

use crate::config::{CitadelConfig, InboxOwnership};
use crate::error::{AppError, Result};
use crate::jobs::executor::JobExecutor;
use crate::jobs::types::ExecutorJobState;
use crate::models::JobDB;
use k8s_openapi::api::batch::v1::Job as K8sJob;
use k8s_openapi::api::core::v1::{
    Capabilities, Container, EmptyDirVolumeSource, EnvVar, PodSecurityContext, PodSpec,
    PodTemplateSpec, ResourceRequirements, SeccompProfile, Secret, SecretVolumeSource,
    SecurityContext, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use tracing::{error, info, warn};

/// Where the job's key Secret is mounted in the main container, and its item.
const JOB_KEY_MOUNT: &str = "/etc/citadel/job-key";
const JOB_KEY_ITEM: &str = "job-key";

/// Name of the per-job Secret holding the job's callback key.
pub(crate) fn job_key_secret_name(job_id: &str) -> String {
    format!("citadel-job-{job_id}-key")
}

/// The per-job key Secret (DESIGN_GOALS DD-33). Its owner reference to
/// the Job is added after the Job exists (the Job's uid is needed).
fn job_key_secret(namespace: &str, job_id: &str, job_key: &str) -> Secret {
    let mut labels = BTreeMap::new();
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "citadel".to_string(),
    );
    labels.insert("citadel/job-id".to_string(), job_id.to_string());
    let mut data = BTreeMap::new();
    data.insert(JOB_KEY_ITEM.to_string(), job_key.to_string());
    Secret {
        metadata: ObjectMeta {
            name: Some(job_key_secret_name(job_id)),
            namespace: Some(namespace.to_string()),
            labels: Some(labels),
            ..Default::default()
        },
        string_data: Some(data),
        type_: Some("Opaque".to_string()),
        ..Default::default()
    }
}

pub struct KubernetesExecutor {
    config: CitadelConfig,
    client: kube::Client,
    namespace: String,
}

impl KubernetesExecutor {
    pub async fn new(config: CitadelConfig) -> Result<Self> {
        // Use the configured kubeconfig path when set, else the default
        // in-cluster / kubeconfig resolution.
        let client = if let Some(path) = &config.kube_config_path {
            let kubeconfig = kube::config::Kubeconfig::read_from(path).map_err(|e| {
                AppError::KubernetesError(format!(
                    "Failed to load kubeconfig from {}: {}",
                    path.display(),
                    e
                ))
            })?;
            let kube_config = kube::Config::from_custom_kubeconfig(
                kubeconfig,
                &kube::config::KubeConfigOptions::default(),
            )
            .await
            .map_err(|e| AppError::KubernetesError(format!("Failed to load kubeconfig: {}", e)))?;
            kube::Client::try_from(kube_config).map_err(|e| {
                AppError::KubernetesError(format!("Failed to create K8s client: {}", e))
            })?
        } else {
            kube::Client::try_default().await.map_err(|e| {
                AppError::KubernetesError(format!("Failed to create K8s client: {}", e))
            })?
        };

        let namespace = config.kube_namespace.clone();
        Ok(Self {
            config,
            client,
            namespace,
        })
    }

    /// Create the Kubernetes Job spec for a given Citadel job
    fn create_job_spec(&self, job: &JobDB, submitted_at: &str) -> Result<K8sJob> {
        Self::create_job_spec_static(&self.config, &self.namespace, job, submitted_at)
    }

    /// Static version for testing without a real K8s client
    pub(crate) fn create_job_spec_static(
        config: &CitadelConfig,
        namespace: &str,
        job: &JobDB,
        submitted_at: &str,
    ) -> Result<K8sJob> {
        let job_name = format!("citadel-job-{}", job.job_id);

        // Shared storage (DD-22). `CitadelConfig::validate_job_storage`
        // already requires the volumes file at startup; this guards configs
        // built in code.
        let job_volumes = config.kube_job_volumes.as_ref().ok_or_else(|| {
            AppError::KubernetesError(
                "CITADEL_KUBE_JOB_VOLUMES_FILE is not set; cannot mount job storage".to_string(),
            )
        })?;
        // Exactly the volumes this job needs (DD-23): inbox and own
        // destination read-write, link sources read-only.
        let destination = match &job.job_type {
            crate::jobs::types::JobType::PublishInbox { destination, .. } => {
                Some(destination.as_str())
            }
            crate::jobs::types::JobType::DeleteInbox { .. } => None,
        };
        let mounts = job_volumes.mounts_for(destination).ok_or_else(|| {
            AppError::InvalidPublishParameters(format!(
                "unknown destination '{}'",
                destination.unwrap_or_default()
            ))
        })?;
        let required = |name: &Option<String>, var: &str| {
            name.clone()
                .filter(|n| !n.trim().is_empty())
                .ok_or_else(|| {
                    AppError::KubernetesError(format!("{var} is not set; cannot mount job storage"))
                })
        };
        // Where job pods reach Citadel. Required at startup too.
        let callback_base = required(
            &config.kube_callback_base_url,
            "CITADEL_KUBE_CALLBACK_BASE_URL",
        )?;

        let job_type_str = match &job.job_type {
            crate::jobs::types::JobType::PublishInbox { .. } => "publish_inbox",
            crate::jobs::types::JobType::DeleteInbox { .. } => "delete_inbox",
        };

        let (cpu_limit, memory_limit) = match &job.job_type {
            crate::jobs::types::JobType::PublishInbox { .. } => (
                &config.queue_publish_cpu_limit,
                &config.queue_publish_memory_limit,
            ),
            crate::jobs::types::JobType::DeleteInbox { .. } => (
                &config.queue_delete_cpu_limit,
                &config.queue_delete_memory_limit,
            ),
        };

        // Build resource limits/requests using BTreeMap<Quantity>
        let mut limits = BTreeMap::new();
        limits.insert("cpu".to_string(), Quantity(cpu_limit.clone()));
        limits.insert("memory".to_string(), Quantity(memory_limit.clone()));

        let mut requests = BTreeMap::new();
        requests.insert("cpu".to_string(), Quantity("500m".to_string()));
        requests.insert("memory".to_string(), Quantity("512Mi".to_string()));

        // Build the job environment: static job coordinates plus the
        // warehouse base and inbox security settings forwarded from this
        // Citadel instance (so citadel-job validates and transfers with the
        // same configuration).
        let mut env = vec![
            EnvVar {
                name: "JOB_ID".to_string(),
                value: Some(job.job_id.clone()),
                value_from: None,
            },
            EnvVar {
                name: "JOB_TYPE".to_string(),
                value: Some(job_type_str.to_string()),
                value_from: None,
            },
            EnvVar {
                name: "INBOX_ID".to_string(),
                value: Some(job.inbox_id.to_string()),
                value_from: None,
            },
            EnvVar {
                name: "CITADEL_CALLBACK_URL".to_string(),
                value: Some(format!(
                    "{}/api/v1/job/callback",
                    callback_base.trim_end_matches('/')
                )),
                value_from: None,
            },
            EnvVar {
                name: "CITADEL_JOB_KEY_FILE".to_string(),
                value: Some(format!("{JOB_KEY_MOUNT}/{JOB_KEY_ITEM}")),
                value_from: None,
            },
            // No callback timestamp/nonce is passed: `citadel-job` mints a
            // fresh pair for every callback/progress send (see job_main.rs
            // `build_callback_request`).
            EnvVar {
                name: "CITADEL_TRANSFER_PARALLELISM".to_string(),
                value: Some(config.transfer_parallelism.to_string()),
                value_from: None,
            },
            EnvVar {
                name: "CITADEL_TRANSFER_CHUNK_SIZE_MB".to_string(),
                value: Some(config.transfer_chunk_size_mb.to_string()),
                value_from: None,
            },
            EnvVar {
                name: "CITADEL_PROGRESS_UPDATE_INTERVAL_SECS".to_string(),
                value: Some(config.progress_update_interval_secs.to_string()),
                value_from: None,
            },
            // No MongoDB settings: the job has no database access; Citadel
            // decides the bail-out in its progress response
            // (DESIGN_GOALS DD-13).
        ];
        // INBOX_PATH / WAREHOUSE_PATH are Citadel's own paths; the shared
        // volumes are mounted at the same paths below.
        for (name, value) in super::job_path_env(config, job)?
            .into_iter()
            .chain(config.inbox_env_vars())
        {
            env.push(EnvVar {
                name,
                value: Some(value),
                value_from: None,
            });
        }

        let container = Container {
            name: "citadel-job".to_string(),
            image: Some(config.job_image.clone()),
            command: Some(vec!["citadel-job".to_string()]),
            env: Some(env),
            resources: Some(ResourceRequirements {
                limits: Some(limits),
                requests: Some(requests),
                ..Default::default()
            }),
            security_context: Some(SecurityContext {
                allow_privilege_escalation: Some(false),
                read_only_root_filesystem: Some(true),
                capabilities: Some(Capabilities {
                    drop: Some(vec!["ALL".to_string()]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            volume_mounts: Some(
                vec![
                    VolumeMount {
                        name: "job-key".to_string(),
                        mount_path: JOB_KEY_MOUNT.to_string(),
                        read_only: Some(true),
                        ..Default::default()
                    },
                    VolumeMount {
                        name: "tmp".to_string(),
                        mount_path: "/tmp".to_string(),
                        ..Default::default()
                    },
                ]
                .into_iter()
                .chain(mounts.iter().map(|m| VolumeMount {
                    name: m.volume.volume.name.clone(),
                    mount_path: m.volume.mount_path.to_string_lossy().to_string(),
                    read_only: Some(m.read_only),
                    ..Default::default()
                }))
                .collect(),
            ),
            ..Default::default()
        };
        let mut container = container;
        let mut volumes = vec![
            Volume {
                // This job's own key (DESIGN_GOALS DD-33), created by
                // `submit` just before the Job. Files are root-owned, so
                // they must be world-readable for the service uid; only this
                // pod mounts them.
                name: "job-key".to_string(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(job_key_secret_name(&job.job_id)),
                    default_mode: Some(0o444),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Volume {
                name: "tmp".to_string(),
                empty_dir: Some(EmptyDirVolumeSource::default()),
                ..Default::default()
            },
        ];
        volumes.extend(mounts.iter().map(|m| m.volume.volume.clone()));
        // Inbox ownership (DESIGN_GOALS F11): an init container takes the
        // inbox over before the main container starts, and passes its result
        // through a shared emptyDir.
        let init_containers = if config.inbox_ownership == InboxOwnership::Enforce {
            volumes.push(Volume {
                name: OWNERSHIP_VOLUME.to_string(),
                empty_dir: Some(EmptyDirVolumeSource::default()),
                ..Default::default()
            });
            if let Some(mounts) = container.volume_mounts.as_mut() {
                mounts.push(VolumeMount {
                    name: OWNERSHIP_VOLUME.to_string(),
                    mount_path: super::OWNERSHIP_REPORT_DIR.to_string(),
                    read_only: Some(true),
                    ..Default::default()
                });
            }
            if let Some(env) = container.env.as_mut() {
                env.push(EnvVar {
                    name: "CITADEL_OWNERSHIP_REPORT".to_string(),
                    value: Some(ownership_report_path()),
                    value_from: None,
                });
            }
            Some(vec![take_ownership_container(
                config,
                job,
                job_type_str,
                container.env.as_deref().unwrap_or_default(),
            )])
        } else {
            None
        };

        let pod_spec = PodSpec {
            init_containers,
            containers: vec![container],
            restart_policy: Some("Never".to_string()),
            service_account_name: Some("citadel-job".to_string()),
            // Neither container calls the Kubernetes API: no token to steal.
            automount_service_account_token: Some(false),
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".to_string(),
                    ..Default::default()
                }),
                run_as_user: Some(i64::from(config.service_uid)),
                run_as_group: Some(i64::from(config.service_gid)),
                // No `fs_group`: the kubelet would recursively chgrp the
                // shared volumes (users' files included) on every pod start.
                // The service account owns what the job writes.
                ..Default::default()
            }),
            volumes: Some(volumes),
            ..Default::default()
        };

        let template = PodTemplateSpec {
            metadata: Some(ObjectMeta {
                name: Some(job_name.clone()),
                namespace: Some(namespace.to_string()),
                ..Default::default()
            }),
            spec: Some(pod_spec),
        };

        // Build annotations using BTreeMap<String, String>
        let mut annotations = BTreeMap::new();
        annotations.insert(
            "citadel/job-max-duration".to_string(),
            config.job_max_duration_secs.to_string(),
        );
        annotations.insert(
            "citadel/job-submitted-at".to_string(),
            submitted_at.to_string(),
        );

        let k8s_job = K8sJob {
            metadata: ObjectMeta {
                name: Some(job_name),
                namespace: Some(namespace.to_string()),
                annotations: Some(annotations),
                ..Default::default()
            },
            spec: Some(k8s_openapi::api::batch::v1::JobSpec {
                active_deadline_seconds: Some(config.job_max_duration_secs as i64),
                ttl_seconds_after_finished: Some(3600),
                // No automatic retry of a failed run; only pods the
                // cluster stopped are replaced (see `pod_failure_policy`).
                backoff_limit: Some(0),
                pod_failure_policy: Some(pod_failure_policy()),
                template,
                ..Default::default()
            }),
            ..Default::default()
        };

        Ok(k8s_job)
    }
}

impl KubernetesExecutor {
    /// Remove the job's key Secret, best effort (missing is fine).
    async fn delete_key_secret(&self, job_id: &str) {
        let secrets_api =
            kube::api::Api::<Secret>::namespaced(self.client.clone(), &self.namespace);
        let name = job_key_secret_name(job_id);
        match secrets_api
            .delete(&name, &kube::api::DeleteParams::default())
            .await
        {
            Ok(_) => {}
            Err(kube::Error::Api(e)) if e.code == 404 => {}
            Err(e) => warn!("Cannot delete key Secret {}: {}", name, e),
        }
    }
}

#[async_trait::async_trait]
impl JobExecutor for KubernetesExecutor {
    /// Create the job's key Secret, then the Job, then make the Job the
    /// Secret's owner so Kubernetes deletes the Secret with the Job (TTL or
    /// cancel). If the Job cannot be created the Secret is removed again.
    async fn submit(&self, job: &JobDB, job_key: &str) -> Result<String> {
        let jobs_api = kube::api::Api::<K8sJob>::namespaced(self.client.clone(), &self.namespace);
        let secrets_api =
            kube::api::Api::<Secret>::namespaced(self.client.clone(), &self.namespace);
        let secret_name = job_key_secret_name(&job.job_id);

        let submitted_at = chrono::Utc::now().to_rfc3339();
        let k8s_job = self.create_job_spec(job, &submitted_at)?;

        // Create or replace (a resubmission after a lost response).
        secrets_api
            .patch(
                &secret_name,
                &kube::api::PatchParams::apply("citadel").force(),
                &kube::api::Patch::Apply(job_key_secret(&self.namespace, &job.job_id, job_key)),
            )
            .await
            .map_err(|e| {
                error!("Failed to create key Secret {}: {}", secret_name, e);
                AppError::KubernetesError(format!("Failed to create job key Secret: {e}"))
            })?;

        let created = match jobs_api
            .create(&kube::api::PostParams::default(), &k8s_job)
            .await
        {
            Ok(created) => created,
            Err(e) => {
                error!("Failed to create Kubernetes job: {}", e);
                self.delete_key_secret(&job.job_id).await;
                return Err(AppError::KubernetesError(format!(
                    "Failed to create K8s job: {}",
                    e
                )));
            }
        };
        let job_name = created.metadata.name.clone().unwrap_or_default();

        // Owner reference: garbage-collect the Secret with the Job. A failure
        // here leaves the Secret until `cancel` or an operator removes it;
        // the key is useless once the job has finished.
        if let Some(uid) = created.metadata.uid.clone() {
            let owner = serde_json::json!({
                "metadata": { "ownerReferences": [{
                    "apiVersion": "batch/v1",
                    "kind": "Job",
                    "name": job_name,
                    "uid": uid,
                }]}
            });
            if let Err(e) = secrets_api
                .patch(
                    &secret_name,
                    &kube::api::PatchParams::default(),
                    &kube::api::Patch::Merge(&owner),
                )
                .await
            {
                warn!("Cannot set the owner of Secret {}: {}", secret_name, e);
            }
        }

        info!(
            "Submitted Kubernetes job {} for citadel job {}",
            job_name, job.job_id
        );
        Ok(job_name)
    }

    async fn cancel(&self, job_id: &str) -> Result<()> {
        let jobs_api = kube::api::Api::<K8sJob>::namespaced(self.client.clone(), &self.namespace);
        let job_name = format!("citadel-job-{}", job_id);

        let delete_params = cancel_delete_params();

        // Normally garbage-collected with the Job; explicit in case the
        // owner reference could not be set.
        self.delete_key_secret(job_id).await;

        match jobs_api.delete(&job_name, &delete_params).await {
            Ok(_) => {
                info!("Deleted Kubernetes job {}", job_name);
                Ok(())
            }
            Err(kube::Error::Api(e)) if e.code == 404 => {
                warn!(
                    "Kubernetes job {} not found (may have already completed)",
                    job_name
                );
                Ok(())
            }
            Err(e) => {
                error!("Failed to delete Kubernetes job {}: {}", job_name, e);
                Err(AppError::KubernetesError(format!(
                    "Failed to cancel K8s job {}: {}",
                    job_name, e
                )))
            }
        }
    }

    async fn status(&self, job_id: &str) -> Result<ExecutorJobState> {
        let jobs_api = kube::api::Api::<K8sJob>::namespaced(self.client.clone(), &self.namespace);
        let job_name = format!("citadel-job-{}", job_id);

        match jobs_api.get(&job_name).await {
            Ok(k8s_job) => Ok(k8s_job_state(&k8s_job)),
            // Removed after `ttlSecondsAfterFinished`, or deleted by a cancel.
            // The outcome is unknown here.
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(ExecutorJobState::NotFound),
            Err(e) => {
                error!("Failed to get Kubernetes job status: {}", e);
                Err(AppError::KubernetesError(format!(
                    "Failed to get K8s job status: {}",
                    e
                )))
            }
        }
    }
}

/// Convert Kubernetes job status to Citadel job status
/// When Kubernetes replaces a failed pod.
///
/// 1. **`Ignore` pods with the `DisruptionTarget` condition**: Kubernetes
///    sets it when the cluster stopped the pod (eviction, including node
///    drains; preemption; taint eviction; pod GC after node loss). The pod is
///    replaced without counting as a failure, and the new run continues the
///    job (the transfer is rerun-safe; `citadel-job` reports `interrupted`,
///    which Citadel does not treat as final).
/// 2. **`FailJob` on any non-zero exit of `citadel-job`**: a real failure is
///    never rerun; the job already reported it.
///
/// Rules are evaluated in order, so a disrupted pod that exited non-zero
/// matches rule 1. Requires Kubernetes >= 1.26 (`podFailurePolicy` and
/// `DisruptionTarget` beta, enabled by default; GA in 1.31). Citadel caps
/// interruptions per job (`MAX_INTERRUPTIONS`), since `Ignore` has no limit.
/// Name of the shared `emptyDir` carrying the take-ownership report.
const OWNERSHIP_VOLUME: &str = "ownership";

/// `CITADEL_OWNERSHIP_REPORT` in both containers.
fn ownership_report_path() -> String {
    format!("{}/ownership.json", super::OWNERSHIP_REPORT_DIR)
}

/// The init container that takes ownership of the inbox (DESIGN_GOALS F11,
/// `storage::ownership`).
///
/// It is the job's only privileged step: uid 0 with just `CHOWN` (change
/// owners), `FOWNER` (set `0700`/`0600` on what it just gave the service
/// account, before listing it: DESIGN_GOALS DD-25) and `DAC_READ_SEARCH`
/// (list the user's `0700` directories; read only, it grants no write
/// access). No privilege escalation, read-only
/// root filesystem, no callback secret, no MongoDB settings: it only sees
/// the inbox volume and the report directory. It always exits 0 and leaves
/// the verdict in the report, so the main container can report a failure
/// with its code through the normal callback.
fn take_ownership_container(
    config: &CitadelConfig,
    job: &JobDB,
    job_type: &str,
    main_env: &[EnvVar],
) -> Container {
    // Only what the walk needs, copied from the main container's values.
    const NEEDED: [&str; 5] = [
        "INBOX_PATH",
        "INBOX_OWNER_UID",
        "CITADEL_SERVICE_UID",
        "CITADEL_SERVICE_GID",
        common::config::TESTING_MODE_VAR,
    ];
    let mut env = vec![
        EnvVar {
            name: "JOB_ID".to_string(),
            value: Some(job.job_id.clone()),
            value_from: None,
        },
        EnvVar {
            name: "JOB_TYPE".to_string(),
            value: Some(job_type.to_string()),
            value_from: None,
        },
        EnvVar {
            name: "CITADEL_OWNERSHIP_REPORT".to_string(),
            value: Some(ownership_report_path()),
            value_from: None,
        },
    ];
    env.extend(
        main_env
            .iter()
            .filter(|e| NEEDED.contains(&e.name.as_str()))
            .cloned(),
    );

    let mut resources = BTreeMap::new();
    resources.insert("cpu".to_string(), Quantity("250m".to_string()));
    resources.insert("memory".to_string(), Quantity("128Mi".to_string()));

    Container {
        name: "take-ownership".to_string(),
        image: Some(config.job_image.clone()),
        command: Some(vec![
            "citadel-job".to_string(),
            "take-ownership".to_string(),
        ]),
        env: Some(env),
        resources: Some(ResourceRequirements {
            limits: Some(resources.clone()),
            requests: Some(resources),
            ..Default::default()
        }),
        security_context: Some(SecurityContext {
            run_as_user: Some(0),
            run_as_group: Some(0),
            run_as_non_root: Some(false),
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                add: Some(vec![
                    "CHOWN".to_string(),
                    "FOWNER".to_string(),
                    "DAC_READ_SEARCH".to_string(),
                ]),
            }),
            ..Default::default()
        }),
        // The inbox's volumes only: the take-over never sees a destination
        // or a link source.
        volume_mounts: Some(
            config
                .kube_job_volumes
                .iter()
                .flat_map(|v| v.inbox_mounts())
                .map(|v| VolumeMount {
                    name: v.volume.name.clone(),
                    mount_path: v.mount_path.to_string_lossy().to_string(),
                    ..Default::default()
                })
                .chain([VolumeMount {
                    name: OWNERSHIP_VOLUME.to_string(),
                    mount_path: super::OWNERSHIP_REPORT_DIR.to_string(),
                    ..Default::default()
                }])
                .collect(),
        ),
        ..Default::default()
    }
}

fn pod_failure_policy() -> k8s_openapi::api::batch::v1::PodFailurePolicy {
    use k8s_openapi::api::batch::v1::{
        PodFailurePolicy, PodFailurePolicyOnExitCodesRequirement,
        PodFailurePolicyOnPodConditionsPattern, PodFailurePolicyRule,
    };
    PodFailurePolicy {
        rules: vec![
            PodFailurePolicyRule {
                action: "Ignore".to_string(),
                on_pod_conditions: Some(vec![PodFailurePolicyOnPodConditionsPattern {
                    type_: "DisruptionTarget".to_string(),
                    status: "True".to_string(),
                }]),
                on_exit_codes: None,
            },
            PodFailurePolicyRule {
                action: "FailJob".to_string(),
                on_exit_codes: Some(PodFailurePolicyOnExitCodesRequirement {
                    container_name: Some("citadel-job".to_string()),
                    operator: "NotIn".to_string(),
                    values: vec![0],
                }),
                on_pod_conditions: None,
            },
        ],
    }
}

/// Delete options for a cancel: `Background` propagation deletes the
/// Job's pods too, so the transfer receives SIGTERM and stops. With the default (`Orphan` for `batch/v1` Jobs created by
/// older clients) the pod would keep running after its Job is gone.
fn cancel_delete_params() -> kube::api::DeleteParams {
    kube::api::DeleteParams::background()
}

/// Map a Kubernetes Job to [`ExecutorJobState`] using its final conditions
/// (`Complete` / `Failed` with status `True`), which Kubernetes sets only
/// once the Job is finished. Pod counters are not used: with retries a
/// `failed` count can be non-zero while another pod still runs.
fn k8s_job_state(k8s_job: &K8sJob) -> ExecutorJobState {
    let conditions = k8s_job
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let is_true = |kind: &str| {
        conditions
            .iter()
            .any(|c| c.type_ == kind && c.status == "True")
    };
    if is_true("Complete") {
        ExecutorJobState::Succeeded
    } else if is_true("Failed") {
        ExecutorJobState::Failed
    } else {
        ExecutorJobState::Running
    }
}

#[cfg(test)]
mod tests {
    use super::storage_tests::storage_config;
    use super::*;

    #[test]
    fn test_create_job_spec() {
        let config = CitadelConfig {
            job_image: "citadel:latest".to_string(),
            bind_address: "0.0.0.0:8081".to_string(),
            transfer_parallelism: 4,
            transfer_chunk_size_mb: 16,
            job_max_duration_secs: 86400,
            queue_publish_cpu_limit: "2".to_string(),
            queue_publish_memory_limit: "4Gi".to_string(),
            queue_delete_cpu_limit: "1".to_string(),
            queue_delete_memory_limit: "2Gi".to_string(),
            ..storage_config()
        };

        let job = JobDB::new(
            "test-job-123".to_string(),
            mongodb::bson::oid::ObjectId::new(),
            crate::jobs::types::JobType::PublishInbox {
                inbox_id: mongodb::bson::oid::ObjectId::new(),
                notify_catalog: true,
                notify_lta: true,
                warehouse_path: "/test/warehouse".to_string(),
                owner_uid: Some(5000),
                declared_size: None,
                destination: "warehouse".to_string(),
            },
            "kubernetes",
        );

        let result = KubernetesExecutor::create_job_spec_static(
            &config,
            "test",
            &job,
            "2024-01-01T00:00:00Z",
        );
        assert!(result.is_ok());

        let k8s_job = result.unwrap();
        assert_eq!(
            k8s_job.metadata.name,
            Some("citadel-job-test-job-123".to_string())
        );
        assert_eq!(k8s_job.metadata.namespace, Some("test".to_string()));

        // Check container config
        if let Some(spec) = &k8s_job.spec {
            let template = &spec.template;
            if let Some(pod_spec) = &template.spec {
                let containers = pod_spec.containers.clone();
                assert_eq!(containers.len(), 1);
                assert_eq!(containers[0].name, "citadel-job");

                // Check security context
                if let Some(sec) = &containers[0].security_context {
                    assert_eq!(sec.allow_privilege_escalation, Some(false));
                    assert_eq!(sec.read_only_root_filesystem, Some(true));
                }

                // The progress cadence is forwarded to citadel-job.
                // No MongoDB setting reaches the job pod (the bail-out
                // decision comes back in the progress response).
                let env = containers[0]
                    .env
                    .clone()
                    .expect("container env must be set");
                let env_map: BTreeMap<String, String> = env
                    .into_iter()
                    .map(|e| (e.name, e.value.unwrap_or_default()))
                    .collect();
                assert_eq!(
                    env_map
                        .get("CITADEL_PROGRESS_UPDATE_INTERVAL_SECS")
                        .map(String::as_str),
                    Some("30")
                );
                assert!(
                    !env_map.keys().any(|k| k.contains("MONGODB")),
                    "no MongoDB settings in the job pod: {env_map:?}"
                );
            }
        }
    }
}
#[cfg(test)]
mod namespace_tests {
    use super::storage_tests::storage_config;
    use super::*;
    use mongodb::bson::oid::ObjectId;

    /// A client for an HTTPS API server can be created. rustls panics here if
    /// the enabled crate features leave no single crypto provider.
    #[tokio::test]
    async fn test_https_client_is_created() {
        let kubeconfig = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            kubeconfig.path(),
            r#"
apiVersion: v1
kind: Config
clusters: [{name: c, cluster: {server: "https://127.0.0.1:6443"}}]
users: [{name: u, user: {token: t}}]
contexts: [{name: x, context: {cluster: c, user: u}}]
current-context: x
"#,
        )
        .unwrap();
        let config = CitadelConfig {
            kube_config_path: Some(kubeconfig.path().to_path_buf()),
            ..storage_config()
        };
        KubernetesExecutor::new(config).await.unwrap();
    }

    /// The configured CITADEL_KUBE_NAMESPACE flows into the K8s job spec.
    #[test]
    fn test_configured_namespace_flows_into_spec() {
        let config = CitadelConfig {
            kube_namespace: "my-jobs-ns".to_string(),
            job_image: "citadel:latest".to_string(),
            bind_address: "0.0.0.0:8081".to_string(),
            transfer_parallelism: 4,
            transfer_chunk_size_mb: 16,
            job_max_duration_secs: 86400,
            queue_publish_cpu_limit: "2".to_string(),
            queue_publish_memory_limit: "4Gi".to_string(),
            queue_delete_cpu_limit: "1".to_string(),
            queue_delete_memory_limit: "2Gi".to_string(),
            ..storage_config()
        };

        let job = JobDB::new(
            "test-job-ns".to_string(),
            ObjectId::new(),
            crate::jobs::types::JobType::PublishInbox {
                inbox_id: ObjectId::new(),
                notify_catalog: true,
                notify_lta: true,
                warehouse_path: "/test/warehouse".to_string(),
                owner_uid: Some(5000),
                declared_size: None,
                destination: "warehouse".to_string(),
            },
            "kubernetes",
        );

        let k8s_job = KubernetesExecutor::create_job_spec_static(
            &config,
            &config.kube_namespace,
            &job,
            "2024-01-01T00:00:00Z",
        )
        .unwrap();
        assert_eq!(k8s_job.metadata.namespace.as_deref(), Some("my-jobs-ns"));
    }

    /// The worker owns callback replay-protection values; the job
    /// spec must not pre-provision a (soon stale) timestamp or nonce.
    #[test]
    fn test_job_spec_has_no_callback_timestamp_or_nonce() {
        let config = storage_config();
        let job = JobDB::new(
            "test-job-env".to_string(),
            ObjectId::new(),
            crate::jobs::types::JobType::PublishInbox {
                inbox_id: ObjectId::new(),
                notify_catalog: false,
                notify_lta: false,
                warehouse_path: "/test/warehouse".to_string(),
                owner_uid: Some(5000),
                declared_size: None,
                destination: "warehouse".to_string(),
            },
            "kubernetes",
        );
        let k8s_job =
            KubernetesExecutor::create_job_spec_static(&config, "ns", &job, "2024-01-01T00:00:00Z")
                .unwrap();
        let env = k8s_job.spec.unwrap().template.spec.unwrap().containers[0]
            .env
            .clone()
            .unwrap_or_default();
        let names: Vec<&str> = env.iter().map(|e| e.name.as_str()).collect();
        assert!(!names.contains(&"CITADEL_CALLBACK_TIMESTAMP"), "{names:?}");
        assert!(!names.contains(&"CITADEL_CALLBACK_NONCE"), "{names:?}");
        assert!(names.contains(&"CITADEL_CALLBACK_URL"), "{names:?}");
    }
}

/// Job pods mount the shared storage at Citadel's own paths and get
/// Citadel's own INBOX_PATH / WAREHOUSE_PATH.
#[cfg(test)]
pub(crate) mod storage_tests {
    use super::*;
    use crate::jobs::types::JobType;
    use mongodb::bson::oid::ObjectId;

    /// Job volumes used by [`storage_config`]: PVCs for the inbox and the
    /// `warehouse` destination, a second destination `other` on its own
    /// volume, one hostPath link source.
    pub(crate) const TEST_VOLUMES: &str = r#"{
        "volumes": {
            "inboxes":   { "mount_path": "/srv/inboxes",
                           "source": { "persistentVolumeClaim": { "claimName": "inbox-pvc" } } },
            "protected": { "mount_path": "/srv/warehouse",
                           "source": { "persistentVolumeClaim": { "claimName": "warehouse-pvc" } } },
            "other-vol": { "mount_path": "/srv/other",
                           "source": { "persistentVolumeClaim": { "claimName": "other-pvc" } } },
            "link-source-0": { "mount_path": "/data/user",
                           "source": { "hostPath": { "path": "/data/user", "type": "Directory" } } }
        },
        "inbox": { "path": "/srv/inboxes", "volumes": ["inboxes"] },
        "destinations": {
            "warehouse": { "path": "/srv/warehouse", "volumes": ["protected"] },
            "other":     { "path": "/srv/other/area", "volumes": ["other-vol"] }
        },
        "link_sources": [ { "path": "/data/user", "volumes": ["link-source-0"] } ]
    }"#;

    /// A Kubernetes-ready config: job volumes set, absolute base paths.
    pub(crate) fn storage_config() -> CitadelConfig {
        let volumes = super::super::job_volumes::parse(TEST_VOLUMES).unwrap();
        let mut config = CitadelConfig {
            kube_callback_base_url: Some("http://citadel.dw.svc.cluster.local:8081/".into()),
            inbox_base_path: "/srv/inboxes".into(),
            destinations: volumes.destination_paths(),
            ..CitadelConfig::default()
        };
        config.inbox.external_symlink_roots = volumes.link_roots();
        config.kube_job_volumes = Some(volumes);
        config
    }

    fn pod(config: &CitadelConfig, job_type: JobType, inbox_id: ObjectId) -> PodSpec {
        let job = JobDB::new("j".to_string(), inbox_id, job_type, "kubernetes");
        KubernetesExecutor::create_job_spec_static(config, "ns", &job, "2024-01-01T00:00:00Z")
            .unwrap()
            .spec
            .unwrap()
            .template
            .spec
            .unwrap()
    }

    fn env(pod: &PodSpec) -> BTreeMap<String, String> {
        pod.containers[0]
            .env
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|e| (e.name, e.value.unwrap_or_default()))
            .collect()
    }

    fn publish(inbox_id: ObjectId, warehouse_path: &str) -> JobType {
        JobType::PublishInbox {
            inbox_id,
            notify_catalog: true,
            notify_lta: true,
            warehouse_path: warehouse_path.to_string(),
            owner_uid: Some(5000),
            declared_size: None,
            destination: "warehouse".to_string(),
        }
    }

    /// A publish's declared size reaches the job (its byte budget); none is
    /// sent when the inbox declared no size.
    #[test]
    fn test_declared_size_is_forwarded() {
        let id = ObjectId::new();
        let config = storage_config();
        let mut job_type = publish(id, "/a");
        if let JobType::PublishInbox { declared_size, .. } = &mut job_type {
            *declared_size = Some(4096);
        }
        assert_eq!(
            env(&pod(&config, job_type, id))["INBOX_DECLARED_BYTES"],
            "4096"
        );
        assert!(!env(&pod(&config, publish(id, "/a"), id)).contains_key("INBOX_DECLARED_BYTES"));
    }

    #[test]
    fn test_pvcs_mounted_at_citadel_base_paths() {
        let id = ObjectId::new();
        let pod = pod(&storage_config(), publish(id, "/exp/run1"), id);

        let volumes = pod.volumes.clone().unwrap();
        let claim = |name: &str| {
            volumes
                .iter()
                .find(|v| v.name == name)
                .and_then(|v| v.persistent_volume_claim.as_ref())
                .map(|c| c.claim_name.clone())
        };
        assert_eq!(claim("inboxes").as_deref(), Some("inbox-pvc"));
        assert_eq!(claim("protected").as_deref(), Some("warehouse-pvc"));
        assert!(
            volumes.iter().all(|v| v.name != "data"),
            "job storage must not be an emptyDir /data volume"
        );

        let mounts: BTreeMap<String, String> = pod.containers[0]
            .volume_mounts
            .clone()
            .unwrap()
            .into_iter()
            .map(|m| (m.name, m.mount_path))
            .collect();
        assert_eq!(mounts["inboxes"], "/srv/inboxes");
        assert_eq!(mounts["protected"], "/srv/warehouse");
        assert!(!mounts.values().any(|p| p == "/data"), "{mounts:?}");
    }

    /// INBOX_PATH is where Citadel created the inbox; WAREHOUSE_PATH is the
    /// inbox's warehouse_path under the protected base (not the inbox id),
    /// and both sit under the mounted volumes and the forwarded base.
    #[test]
    fn test_publish_paths_match_citadel() {
        let id = ObjectId::new();
        let env = env(&pod(&storage_config(), publish(id, "/exp/run1"), id));
        assert_eq!(env["INBOX_PATH"], format!("/srv/inboxes/{}", id.to_hex()));
        assert_eq!(env["WAREHOUSE_PATH"], "/srv/warehouse/exp/run1");
        assert_eq!(env["CITADEL_PROTECTED_BASE_PATH"], "/srv/warehouse");
    }

    #[test]
    fn test_delete_has_no_warehouse_path() {
        let id = ObjectId::new();
        let env = env(&pod(
            &storage_config(),
            JobType::DeleteInbox {
                inbox_id: id,
                owner_uid: Some(5000),
            },
            id,
        ));
        assert_eq!(env["INBOX_PATH"], format!("/srv/inboxes/{}", id.to_hex()));
        assert!(!env.contains_key("WAREHOUSE_PATH"));
    }

    /// DESIGN_GOALS DD-33: the pod mounts only its own job's key
    /// Secret and is told where the key is; the master callback secret is
    /// not mounted.
    #[test]
    fn test_pod_mounts_only_its_job_key() {
        let id = ObjectId::new();
        let config = storage_config();
        let job_id = "j"; // the id `pod()` gives its job
        let pod = pod(&config, publish(id, "/a"), id);
        let secrets: Vec<_> = pod
            .volumes
            .clone()
            .unwrap()
            .into_iter()
            .filter_map(|v| v.secret.map(|s| (v.name, s)))
            .collect();
        assert_eq!(secrets.len(), 1, "exactly one Secret volume");
        let (name, secret) = &secrets[0];
        assert_eq!(name, "job-key");
        assert_eq!(
            secret.secret_name.as_deref(),
            Some(format!("citadel-job-{job_id}-key").as_str())
        );
        let env: BTreeMap<_, _> = pod.containers[0]
            .env
            .clone()
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.value.unwrap_or_default()))
            .collect();
        assert_eq!(env["CITADEL_JOB_KEY_FILE"], "/etc/citadel/job-key/job-key");
        assert!(!env.contains_key("CITADEL_CALLBACK_SECRET_FILE"));

        let secret = job_key_secret("ns", job_id, "abc");
        assert_eq!(secret.metadata.name, Some(job_key_secret_name(job_id)));
        assert_eq!(secret.string_data.unwrap()["job-key"], "abc");
    }

    /// Cancelling deletes the pods too, so the transfer is stopped.
    #[test]
    fn test_cancel_deletes_pods_in_background() {
        let params = cancel_delete_params();
        assert!(matches!(
            params.propagation_policy,
            Some(kube::api::PropagationPolicy::Background)
        ));
    }

    /// Only the Job's final conditions decide the outcome.
    #[test]
    fn test_k8s_job_state_uses_final_conditions() {
        use k8s_openapi::api::batch::v1::{JobCondition, JobStatus as K8sStatus};
        let job = |conditions: Vec<(&str, &str)>, failed: i32| K8sJob {
            status: Some(K8sStatus {
                failed: Some(failed),
                conditions: Some(
                    conditions
                        .into_iter()
                        .map(|(t, s)| JobCondition {
                            type_: t.to_string(),
                            status: s.to_string(),
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            k8s_job_state(&job(vec![("Complete", "True")], 0)),
            ExecutorJobState::Succeeded
        );
        assert_eq!(
            k8s_job_state(&job(vec![("Failed", "True")], 2)),
            ExecutorJobState::Failed
        );
        // A failed pod with a retry still running is not finished.
        assert_eq!(k8s_job_state(&job(vec![], 1)), ExecutorJobState::Running);
        assert_eq!(
            k8s_job_state(&job(vec![("Complete", "False")], 0)),
            ExecutorJobState::Running
        );
        assert_eq!(k8s_job_state(&K8sJob::default()), ExecutorJobState::Running);
    }

    /// No retry of failed runs; only cluster-stopped pods are replaced.
    #[test]
    fn test_job_spec_reruns_only_disrupted_pods() {
        let id = ObjectId::new();
        let job = JobDB::new("j".to_string(), id, publish(id, "/a"), "kubernetes");
        let spec = KubernetesExecutor::create_job_spec_static(&storage_config(), "ns", &job, "t")
            .unwrap()
            .spec
            .unwrap();
        assert_eq!(spec.backoff_limit, Some(0));
        let rules = spec.pod_failure_policy.expect("policy").rules;
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].action, "Ignore");
        let cond = &rules[0].on_pod_conditions.as_ref().unwrap()[0];
        assert_eq!(
            (cond.type_.as_str(), cond.status.as_str()),
            ("DisruptionTarget", "True")
        );
        assert_eq!(rules[1].action, "FailJob");
        let codes = rules[1].on_exit_codes.as_ref().unwrap();
        assert_eq!(codes.container_name.as_deref(), Some("citadel-job"));
        assert_eq!(
            (codes.operator.as_str(), codes.values.clone()),
            ("NotIn", vec![0])
        );
    }

    /// The job callback URL comes from CITADEL_KUBE_CALLBACK_BASE_URL.
    #[test]
    fn test_callback_url_uses_configured_base() {
        let id = ObjectId::new();
        let env = env(&pod(&storage_config(), publish(id, "/a"), id));
        assert_eq!(
            env["CITADEL_CALLBACK_URL"],
            "http://citadel.dw.svc.cluster.local:8081/api/v1/job/callback"
        );
    }

    /// Job pods get no service-account token and the runtime's default
    /// seccomp profile.
    #[test]
    fn test_pod_hardening() {
        let id = ObjectId::new();
        let pod = pod(&storage_config(), publish(id, "/a"), id);
        assert_eq!(pod.automount_service_account_token, Some(false));
        let seccomp = pod.security_context.unwrap().seccomp_profile.unwrap();
        assert_eq!(seccomp.type_, "RuntimeDefault");
    }

    /// DD-23: a publish mounts its own destination's volumes
    /// read-write and no other destination; its paths come from that
    /// destination. An unknown destination is an error.
    #[test]
    fn test_publish_uses_its_destination() {
        let id = ObjectId::new();
        let mut job_type = publish(id, "/exp/run1");
        if let JobType::PublishInbox { destination, .. } = &mut job_type {
            *destination = "other".to_string();
        }
        let pod = pod(&storage_config(), job_type.clone(), id);
        let mounts: BTreeMap<String, Option<bool>> = pod.containers[0]
            .volume_mounts
            .clone()
            .unwrap()
            .into_iter()
            .map(|m| (m.name, m.read_only))
            .collect();
        assert_eq!(mounts["other-vol"], Some(false));
        assert_eq!(mounts["inboxes"], Some(false));
        assert_eq!(mounts["link-source-0"], Some(true));
        assert!(!mounts.contains_key("protected"), "{mounts:?}");
        let env = env(&pod);
        assert_eq!(env["WAREHOUSE_PATH"], "/srv/other/area/exp/run1");
        assert_eq!(env["CITADEL_PROTECTED_BASE_PATH"], "/srv/other/area");

        if let JobType::PublishInbox { destination, .. } = &mut job_type {
            *destination = "nope".to_string();
        }
        let job = JobDB::new("j".to_string(), id, job_type, "kubernetes");
        assert!(
            KubernetesExecutor::create_job_spec_static(&storage_config(), "ns", &job, "t").is_err()
        );
    }

    #[test]
    fn test_missing_job_volumes_is_an_error() {
        let id = ObjectId::new();
        let job = JobDB::new("j".to_string(), id, publish(id, "/a"), "kubernetes");
        let config = CitadelConfig {
            kube_job_volumes: None,
            ..storage_config()
        };
        assert!(KubernetesExecutor::create_job_spec_static(&config, "ns", &job, "t").is_err());
    }

    /// DD-22: link sources are mounted read-only at their paths in the
    /// main container only, and their paths reach the job as the allowed
    /// external-symlink roots. The init container sees only the inbox.
    #[test]
    fn test_link_sources_are_read_only() {
        let id = ObjectId::new();
        let pod = pod(&storage_config(), publish(id, "/a"), id);
        let link = pod.containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == "link-source-0")
            .expect("link source mounted");
        assert_eq!(link.mount_path, "/data/user");
        assert_eq!(link.read_only, Some(true));
        let volume = pod
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == "link-source-0")
            .unwrap();
        assert_eq!(volume.host_path.as_ref().unwrap().path, "/data/user");
        assert_eq!(
            env(&pod)["CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS"],
            "/data/user"
        );
        let init_mounts: Vec<_> = pod.init_containers.as_ref().unwrap()[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.name.clone())
            .collect();
        assert!(!init_mounts.iter().any(|m| m.starts_with("link-source")));
    }

    /// DESIGN_GOALS F11: an init container takes the inbox over with just
    /// `CHOWN` + `FOWNER` + `DAC_READ_SEARCH` as uid 0; the main container stays the
    /// unprivileged service account and reads the init container's report.
    #[test]
    fn test_take_ownership_init_container() {
        let id = ObjectId::new();
        let config = CitadelConfig {
            service_uid: 2001,
            service_gid: 2002,
            ..storage_config()
        };
        let pod = pod(&config, publish(id, "/a"), id);

        let init = pod.init_containers.as_ref().expect("init container");
        assert_eq!(init.len(), 1);
        let init = &init[0];
        assert_eq!(
            init.command.as_deref(),
            Some(&["citadel-job".to_string(), "take-ownership".to_string()][..])
        );
        let sec = init.security_context.as_ref().unwrap();
        assert_eq!(sec.run_as_user, Some(0));
        assert_eq!(sec.run_as_non_root, Some(false));
        assert_eq!(sec.allow_privilege_escalation, Some(false));
        assert_eq!(sec.read_only_root_filesystem, Some(true));
        let caps = sec.capabilities.as_ref().unwrap();
        assert_eq!(caps.drop.as_deref(), Some(&["ALL".to_string()][..]));
        assert_eq!(
            caps.add.as_deref(),
            Some(
                &[
                    "CHOWN".to_string(),
                    "FOWNER".to_string(),
                    "DAC_READ_SEARCH".to_string()
                ][..]
            )
        );

        // Only what the walk needs: no MongoDB URI, no callback secret.
        let init_env: BTreeMap<_, _> = init
            .env
            .clone()
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.value.unwrap_or_default()))
            .collect();
        assert_eq!(
            init_env["INBOX_PATH"],
            format!("/srv/inboxes/{}", id.to_hex())
        );
        assert_eq!(init_env["INBOX_OWNER_UID"], "5000");
        assert_eq!(init_env["CITADEL_SERVICE_UID"], "2001");
        assert_eq!(init_env["CITADEL_SERVICE_GID"], "2002");
        assert_eq!(init_env["JOB_TYPE"], "publish_inbox");
        assert_eq!(
            init_env["CITADEL_OWNERSHIP_REPORT"],
            "/run/citadel/ownership.json"
        );
        assert!(!init_env.contains_key("CITADEL_MONGODB_URI"));
        let init_mounts: Vec<_> = init
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(init_mounts, ["inboxes", "ownership"]);

        // Main container: unprivileged service account, reads the report.
        let main = &pod.containers[0];
        let caps = main
            .security_context
            .as_ref()
            .unwrap()
            .capabilities
            .as_ref()
            .unwrap();
        assert!(caps.add.is_none());
        assert_eq!(
            env(&pod)["CITADEL_OWNERSHIP_REPORT"],
            "/run/citadel/ownership.json"
        );
        let report_mount = main
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == "ownership")
            .expect("report mount");
        assert_eq!(report_mount.read_only, Some(true));
        let pod_sec = pod.security_context.as_ref().unwrap();
        assert_eq!(pod_sec.run_as_user, Some(2001));
        assert_eq!(pod_sec.run_as_group, Some(2002));
        assert_eq!(pod_sec.run_as_non_root, Some(true));
        // fsGroup would make the kubelet chgrp the users' files.
        assert_eq!(pod_sec.fs_group, None);
    }

    /// Ownership off (testing mode): no init container, no report.
    #[test]
    fn test_no_init_container_when_ownership_off() {
        let id = ObjectId::new();
        let config = CitadelConfig {
            inbox_ownership: crate::config::InboxOwnership::Off,
            ..storage_config()
        };
        let pod = pod(&config, publish(id, "/a"), id);
        assert!(pod.init_containers.is_none());
        assert!(!env(&pod).contains_key("CITADEL_OWNERSHIP_REPORT"));
        assert!(pod.volumes.unwrap().iter().all(|v| v.name != "ownership"));
    }
}
