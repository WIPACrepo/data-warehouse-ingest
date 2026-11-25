//! A source swapped between the scan and the copy is never copied
//! (REVIEW.md rev. 2, B20).

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;

use crate::storage::transfer::{
    CopySource, TransferContext, TransferCounters, TransferError, copy_file_worker, dev_ino,
    open_verified_source,
};

/// The identity the scan would record for `path`.
fn approved(path: &Path, follow_symlinks: bool) -> CopySource {
    let meta = if follow_symlinks {
        fs::metadata(path).unwrap()
    } else {
        fs::symlink_metadata(path).unwrap()
    };
    CopySource {
        path: path.to_path_buf(),
        expected: dev_ino(&meta),
        follow_symlinks,
    }
}

fn is_changed<T>(r: crate::storage::transfer::Result<T>) -> bool {
    matches!(r, Err(TransferError::SourceChangedDuringTransfer(_)))
}

#[tokio::test]
async fn test_unchanged_file_opens() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "data").unwrap();
    assert!(open_verified_source(&approved(&file, false)).await.is_ok());
}

/// The classic attack: the checked file is replaced by a symlink to a file
/// outside the inbox.
#[tokio::test]
async fn test_file_swapped_for_symlink_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("outside-secret");
    fs::write(&secret, "secret").unwrap();
    let inbox = dir.path().join("inbox");
    fs::create_dir(&inbox).unwrap();
    let file = inbox.join("a.txt");
    fs::write(&file, "data").unwrap();
    let source = approved(&file, false);

    fs::remove_file(&file).unwrap();
    symlink(&secret, &file).unwrap();

    assert!(is_changed(open_verified_source(&source).await));
}

/// Replaced by a different regular file: different inode.
#[tokio::test]
async fn test_file_replaced_by_other_file_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "data").unwrap();
    let source = approved(&file, false);
    let other = dir.path().join("other");
    fs::write(&other, "other").unwrap();
    fs::rename(&other, &file).unwrap();

    assert!(is_changed(open_verified_source(&source).await));
}

/// A directory along the path is swapped for a symlink to a look-alike tree
/// elsewhere. `O_NOFOLLOW` alone would not catch this (it only covers the
/// last component); the inode check does.
#[tokio::test]
async fn test_parent_directory_swapped_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = dir.path().join("inbox");
    fs::create_dir_all(inbox.join("sub")).unwrap();
    let file = inbox.join("sub/a.txt");
    fs::write(&file, "data").unwrap();
    let source = approved(&file, false);

    let lookalike = dir.path().join("elsewhere");
    fs::create_dir(&lookalike).unwrap();
    fs::write(lookalike.join("a.txt"), "secret").unwrap();
    fs::rename(inbox.join("sub"), inbox.join("sub-old")).unwrap();
    symlink(&lookalike, inbox.join("sub")).unwrap();

    assert!(is_changed(open_verified_source(&source).await));
}

/// An approved symlink is opened through the link; retargeting it after the
/// scan is caught.
#[tokio::test]
async fn test_approved_symlink_works_and_retarget_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.txt");
    fs::write(&target, "data").unwrap();
    let link = dir.path().join("link");
    symlink(&target, &link).unwrap();
    let source = approved(&link, true);
    assert!(open_verified_source(&source).await.is_ok());

    let other = dir.path().join("other.txt");
    fs::write(&other, "secret").unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&other, &link).unwrap();
    assert!(is_changed(open_verified_source(&source).await));
}

/// In the copy worker a changed source copies nothing and fails the whole
/// transfer at once, whatever the per-file error threshold.
#[tokio::test]
async fn test_worker_aborts_transfer_on_changed_source() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "data").unwrap();
    let mut source = approved(&file, false);
    source.expected.1 += 1; // as if the file had been swapped after the scan
    let target = dir.path().join("copy.txt");
    let context = Arc::new(TransferContext::new(100));

    let result = copy_file_worker(
        source,
        target.clone(),
        1024,
        context.clone(),
        Arc::new(TransferCounters::new()),
        None,
        None,
    )
    .await;

    assert!(is_changed(result));
    assert!(
        context.is_cancelled(),
        "must fail the transfer, not count as one error"
    );
    assert!(!target.exists(), "nothing may be written");
}
