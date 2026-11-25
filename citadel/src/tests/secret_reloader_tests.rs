//! Startup loading of the job callback secret (REVIEW.md rev. 2, B8).

use crate::secret_reloader::load_required_callback_secret;

#[test]
fn test_required_secret_is_trimmed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("callback-secret");
    std::fs::write(&path, "  s3cret\n").unwrap();
    assert_eq!(load_required_callback_secret(&path).unwrap(), "s3cret");
}

/// Citadel must not start without a secret: missing and blank files are
/// errors that name the variable.
#[test]
fn test_missing_or_blank_secret_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent");
    let blank = dir.path().join("blank");
    std::fs::write(&blank, " \n\t").unwrap();
    for path in [missing, blank] {
        let err = load_required_callback_secret(&path).unwrap_err();
        assert!(err.contains("CITADEL_JOB_CALLBACK_SECRET_FILE"), "{err}");
    }
}
