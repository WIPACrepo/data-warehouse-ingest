//! Citadel unit and integration tests

pub mod test_utils;

#[cfg(all(test, unix))]
mod mkinbox_tests;
#[cfg(all(test, unix))]
mod ownership_tests;

/// Test the job builders
#[cfg(test)]
mod builder_tests {
    use super::test_utils::builders::{
        JobBuilder, default_test_job, failed_job, queued_delete_job, queued_publish_job,
        running_publish_job,
    };
    use crate::jobs::types::{JobStatus, JobType};

    #[test]
    fn test_default_test_job() {
        let job = default_test_job();
        assert_eq!(job.job_id, "test-job-001");
        assert_eq!(job.status, JobStatus::Queued);
        assert!(matches!(job.job_type, JobType::PublishInbox { .. }));
        assert_eq!(job.executor.executor_type, "mock");
    }

    #[test]
    fn test_queued_publish_job() {
        let job = queued_publish_job();
        assert_eq!(job.status, JobStatus::Queued);
        assert!(matches!(job.job_type, JobType::PublishInbox { .. }));
    }

    #[test]
    fn test_running_publish_job() {
        let job = running_publish_job();
        assert_eq!(job.status, JobStatus::Running);
        assert!(job.executor.executor_id.is_some());
    }

    #[test]
    fn test_queued_delete_job() {
        let job = queued_delete_job();
        assert_eq!(job.status, JobStatus::Queued);
        assert!(matches!(job.job_type, JobType::DeleteInbox { .. }));
    }

    #[test]
    fn test_failed_job() {
        let job = failed_job();
        assert_eq!(job.status, JobStatus::Failed);
    }

    #[test]
    fn test_custom_job_builder() {
        let job = JobBuilder::default()
            .job_id("custom-123")
            .status(JobStatus::Completed)
            .executor_type("kubernetes")
            .executor_id(Some("citadel-job-custom-123".to_string()))
            .build();

        assert_eq!(job.job_id, "custom-123");
        assert_eq!(job.status, JobStatus::Completed);
        assert_eq!(job.executor.executor_type, "kubernetes");
        assert_eq!(
            job.executor.executor_id,
            Some("citadel-job-custom-123".to_string())
        );
    }
}

/// Config parsing: auth settings live in common, the
/// job-status poller interval is its own knob.
#[cfg(test)]
mod config_tests {
    use crate::config::{
        CitadelConfig, JobExecutorType, parse_inbox_collection, parse_job_executor,
        parse_job_status_poll_interval, parse_positive_secs,
    };

    #[test]
    fn test_job_status_poll_interval_default_is_30() {
        assert_eq!(CitadelConfig::default().job_status_poll_interval_secs, 30);
    }

    #[test]
    fn test_parse_job_status_poll_interval() {
        assert_eq!(parse_job_status_poll_interval("45").unwrap(), 45);
        assert_eq!(parse_job_status_poll_interval(" 5 ").unwrap(), 5);
        assert!(parse_job_status_poll_interval("0").is_err());
        assert!(parse_job_status_poll_interval("-1").is_err());
        assert!(parse_job_status_poll_interval("soon").is_err());
    }

    /// The inbox collection is configurable (default `inboxes`, matching
    /// Barbican's default); a blank name is rejected.
    #[test]
    fn test_inbox_collection_default_and_parse() {
        assert_eq!(CitadelConfig::default().mongodb_inbox_collection, "inboxes");
        assert_eq!(parse_inbox_collection("inbox_v2").unwrap(), "inbox_v2");
        assert!(parse_inbox_collection("").is_err());
        assert!(parse_inbox_collection("  ").is_err());
    }

    /// URLs the service calls need https outside testing mode; the callback
    /// URL only matters with the Kubernetes executor.
    #[test]
    fn test_validate_service_urls() {
        let https = CitadelConfig {
            barbican_api_url: "https://barbican.example.org".into(),
            ..CitadelConfig::default()
        };
        assert!(https.validate_service_urls(false).is_ok());
        // Default http://barbican:8080: testing mode only.
        assert!(CitadelConfig::default().validate_service_urls(true).is_ok());
        let err = CitadelConfig::default()
            .validate_service_urls(false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("CITADEL_BARBICAN_API_URL"), "{err}");

        let k8s = CitadelConfig {
            job_executor: JobExecutorType::Kubernetes,
            kube_callback_base_url: Some("http://citadel.dw.svc:8081".into()),
            ..https.clone()
        };
        let err = k8s.validate_service_urls(false).unwrap_err().to_string();
        assert!(err.contains("CITADEL_KUBE_CALLBACK_BASE_URL"), "{err}");
        let k8s = CitadelConfig {
            kube_callback_base_url: Some("https://citadel.example.org".into()),
            ..k8s
        };
        assert!(k8s.validate_service_urls(false).is_ok());
    }

    /// `CITADEL_DESTINATIONS` and the destination rules: valid names, no
    /// overlap with each other or the inbox base.
    #[test]
    fn test_destinations_config() {
        use crate::config::parse_destinations;
        let d = parse_destinations(" sim=/data/sim , raw=/mnt/raw ").unwrap();
        assert_eq!(d["raw"], std::path::PathBuf::from("/mnt/raw"));
        assert!(parse_destinations("sim").is_err());
        assert!(parse_destinations("a=/x,a=/y").is_err());

        let with = |pairs: &[(&str, &str)]| CitadelConfig {
            inbox_base_path: "/data/inboxes".into(),
            destinations: pairs
                .iter()
                .map(|(n, p)| (n.to_string(), p.into()))
                .collect(),
            ..CitadelConfig::default()
        };
        assert!(
            with(&[("sim", "/data/sim"), ("raw", "/mnt/raw")])
                .validate_destinations()
                .is_ok()
        );
        for bad in [
            vec![],
            vec![("Sim", "/data/sim")],
            vec![("sim", "/data/inboxes/x")],
            vec![("sim", "/data")],
            vec![("a", "/data/sim"), ("b", "/data/sim/sub")],
        ] {
            assert!(with(&bad).validate_destinations().is_err(), "{bad:?}");
        }
    }

    /// The Kubernetes executor needs the job volumes file and absolute base
    /// paths; the mock executor needs neither.
    #[test]
    fn test_validate_job_storage() {
        let ready = CitadelConfig {
            job_executor: JobExecutorType::Kubernetes,
            inbox_base_path: "/srv/inboxes".into(),
            protected_base_path: "/srv/warehouse".into(),
            kube_job_volumes: Some(
                crate::jobs::executor::job_volumes::parse(
                    crate::jobs::executor::kubernetes::storage_tests::TEST_VOLUMES,
                )
                .unwrap(),
            ),
            kube_callback_base_url: Some("http://citadel.dw.svc:8081".into()),
            ..CitadelConfig::default()
        };
        assert!(ready.validate_job_storage().is_ok());

        let mut non_atomic = ready.clone();
        non_atomic.inbox.atomic_transfer = false;
        let cases: [(&str, CitadelConfig); 5] = [
            (
                "CITADEL_KUBE_CALLBACK_BASE_URL",
                CitadelConfig {
                    kube_callback_base_url: None,
                    ..ready.clone()
                },
            ),
            (
                "CITADEL_KUBE_CALLBACK_BASE_URL",
                CitadelConfig {
                    kube_callback_base_url: Some("citadel:8081".into()),
                    ..ready.clone()
                },
            ),
            ("CITADEL_INBOX_ATOMIC_TRANSFER", non_atomic),
            (
                "CITADEL_KUBE_JOB_VOLUMES_FILE",
                CitadelConfig {
                    kube_job_volumes: None,
                    ..ready.clone()
                },
            ),
            (
                "CITADEL_INBOX_BASE_PATH",
                CitadelConfig {
                    inbox_base_path: "./data/inboxes".into(),
                    ..ready.clone()
                },
            ),
        ];
        for (var, config) in cases {
            let err = config.validate_job_storage().unwrap_err();
            assert!(err.to_string().contains(var), "{var}: {err}");
        }

        // The defaults (relative paths, no PVCs) are fine for the mock executor.
        let mock = CitadelConfig {
            job_executor: JobExecutorType::Mock,
            ..CitadelConfig::default()
        };
        assert!(mock.validate_job_storage().is_ok());
    }

    /// Request timeout vs. the Barbican call budget: defaults are
    /// 3 x 5 s + 1 s + 2 s = 18 s < 25 s; a timeout at or below the budget is
    /// a startup error.
    #[test]
    fn test_request_timeout_covers_barbican_budget() {
        let c = CitadelConfig::default();
        assert_eq!(c.barbican_call_budget_secs(), 18);
        assert!(c.validate_request_timeout().is_ok());
        let tight = CitadelConfig {
            request_timeout_secs: 18,
            ..CitadelConfig::default()
        };
        let err = tight.validate_request_timeout().unwrap_err();
        assert!(
            err.to_string().contains("CITADEL_REQUEST_TIMEOUT_SECS"),
            "{err}"
        );
        // Backoff doubles and is capped at 30 s per wait.
        let slow = CitadelConfig {
            barbican_api_retry_max: 5,
            barbican_api_retry_backoff_ms: 20_000,
            barbican_api_timeout_secs: 1,
            ..CitadelConfig::default()
        };
        assert_eq!(slow.barbican_call_budget_secs(), 6 + 20 + 30 + 30 + 30 + 30);
    }

    /// The breaker threshold is its own setting (default 5), no longer
    /// the retry count (default 2).
    #[test]
    fn test_breaker_threshold_is_independent_of_retries() {
        let c = CitadelConfig::default();
        assert_eq!(c.barbican_breaker_threshold, 5);
        assert_eq!(c.barbican_api_retry_max, 2);
    }

    /// The executor name is checked; anything else used to mean
    /// Kubernetes silently.
    #[test]
    fn test_job_executor_parse() {
        assert_eq!(
            parse_job_executor("kubernetes").unwrap(),
            JobExecutorType::Kubernetes
        );
        assert_eq!(parse_job_executor(" Mock ").unwrap(), JobExecutorType::Mock);
        for bad in ["", "k8s", "local"] {
            let err = parse_job_executor(bad).unwrap_err();
            assert!(
                err.to_string().contains("CITADEL_JOB_EXECUTOR"),
                "{bad}: {err}"
            );
        }
    }

    /// The cancel grace period defaults to 60 s and must be >= 1.
    #[test]
    fn test_cancel_grace_default_and_parse() {
        assert_eq!(CitadelConfig::default().job_cancel_grace_secs, 60);
        let var = "CITADEL_JOB_CANCEL_GRACE_SECS";
        assert_eq!(parse_positive_secs(var, " 90 ").unwrap(), 90);
        for bad in ["0", "-1", "soon"] {
            let err = parse_positive_secs(var, bad).unwrap_err();
            assert!(err.to_string().contains(var), "{bad}: {err}");
        }
    }

    /// Citadel's auth settings are read with the CITADEL prefix by common.
    #[test]
    fn test_citadel_auth_prefix() {
        let cfg = common::AuthConfig::from_lookup("CITADEL", |name| match name {
            "CITADEL_KEYCLOAK_URL" => Some("https://kc.example.com".into()),
            "CITADEL_KEYCLOAK_REALM" => Some("r".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.issuer(), "https://kc.example.com/realms/r");
        assert_eq!(cfg.audience(), "citadel");
    }
}
