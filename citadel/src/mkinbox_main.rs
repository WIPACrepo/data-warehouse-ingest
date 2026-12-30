//! `citadel-mkinbox <inbox-id-hex> <uid> <gid>`: chown a new inbox
//! directory to its user. Installed setuid root; see
//! `citadel::storage::mkinbox` for what it checks and why.
//!
//! It reads no environment variables and its configuration only from the
//! fixed, root-owned `/etc/citadel/mkinbox.conf`. Errors go to stderr; the
//! exit status says what kind (`citadel::storage::mkinbox::exit`).

use std::path::Path;

use citadel::storage::mkinbox::{CONFIG_PATH, exit, run};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // SAFETY: getuid has no preconditions and cannot fail. The real uid is
    // the caller's (the effective uid is root through the setuid bit).
    let caller = unsafe { nix::libc::getuid() };
    match run(Path::new(CONFIG_PATH), 0, &args, caller) {
        Ok(()) => std::process::exit(exit::OK),
        Err(e) => {
            eprintln!("citadel-mkinbox: {e}");
            std::process::exit(e.exit_code());
        }
    }
}
