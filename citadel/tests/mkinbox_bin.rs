//! `citadel-mkinbox` as a process (DESIGN_GOALS F11). Its configuration
//! path is fixed (`/etc/citadel/mkinbox.conf`); on a machine without that
//! file the helper must refuse before doing anything, whatever its
//! arguments and environment. No services needed.

#![cfg(unix)]

use std::process::Command;

use citadel::storage::mkinbox::{CONFIG_PATH, exit};

#[test]
fn without_its_configuration_the_helper_refuses() {
    if std::path::Path::new(CONFIG_PATH).exists() {
        eprintln!("skipped: {CONFIG_PATH} exists on this machine");
        return;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_citadel-mkinbox"))
        .args(["65a1b2c3d4e5f6a7b8c9d0e1", "5000", "5000"])
        // The environment must not be able to point it elsewhere.
        .env("CITADEL_INBOX_BASE_PATH", "/tmp")
        .env("MKINBOX_CONFIG", "/tmp/evil.conf")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(exit::CONFIG));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(CONFIG_PATH), "{stderr}");
}
