#[test]
fn test_logging_setup_function_exists() {
    // Compile-time check that the function exists with the right signature
    let _func: fn(&str) = crate::config::logging_setup;
}

#[test]
fn test_shutdown_signal_function_exists() {
    // Compile-time check that the function exists with the right signature
    let _ = crate::config::shutdown_signal;
}

/// Production unless `CI_TESTING` is set to a non-empty value.
#[test]
fn test_testing_mode_flag() {
    use crate::config::is_testing_mode;
    let with = |v: Option<&str>| {
        let v = v.map(str::to_string);
        is_testing_mode(move |name| (name == "CI_TESTING").then(|| v.clone()).flatten())
    };
    assert!(!with(None));
    assert!(!with(Some("")));
    assert!(!with(Some("  ")));
    for v in ["1", "true", "yes", "anything", "false"] {
        assert!(with(Some(v)), "{v}");
    }
}

/// Service URLs: http(s) with a host; https outside testing mode.
#[test]
fn test_check_service_url() {
    use crate::config::check_service_url;
    assert!(check_service_url("X", "https://svc.example.org", false).is_ok());
    assert!(check_service_url("X", "http://svc:8080", true).is_ok());
    let err = check_service_url("X", "http://svc:8080", false).unwrap_err();
    assert!(err.contains("X") && err.contains("https"), "{err}");
    for bad in ["svc:8080", "ftp://svc", "", "https://"] {
        assert!(check_service_url("X", bad, true).is_err(), "{bad}");
    }
}
