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

/// B19: production unless `CI_TESTING` is set to a non-empty value.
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
