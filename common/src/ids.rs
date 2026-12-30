//! Which numeric uids/gids may own an inbox (DESIGN_GOALS F11).
//!
//! One rule, applied by Barbican (ids from the token), the setuid helper
//! `citadel-mkinbox` (ids it chowns a new inbox to) and the take-over step
//! (the owner uid it accepts files from): an id must lie in a configured
//! range and must not be one of the [`RESERVED_IDS`].
//!
//! The reserved values are refused whatever the range: `4294967295` is
//! `(uid_t)-1`, which `chown`/`fchownat` treat as "leave unchanged" (a chown
//! to it silently does nothing); `65535` is the 16-bit `-1`; `65534` is
//! `nobody`/`nogroup`, shared by unrelated processes.
//!
//! The ids themselves come from the token. Usernames and `uidNumber` /
//! `gidNumber` must be read-only for users (a read-only LDAP federation in
//! Keycloak); otherwise a user could claim another user's ids or inboxes.

/// Ids never accepted as an inbox owner.
pub const RESERVED_IDS: [u32; 3] = [65534, 65535, u32::MAX];
/// Default lowest id (system accounts are below).
pub const DEFAULT_MIN_ID: u32 = 1000;
/// Default highest id (classic user range, below `nobody`).
pub const DEFAULT_MAX_ID: u32 = 65533;

/// An inclusive range of acceptable owner ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdRange {
    pub min: u32,
    pub max: u32,
}

impl Default for IdRange {
    fn default() -> Self {
        Self {
            min: DEFAULT_MIN_ID,
            max: DEFAULT_MAX_ID,
        }
    }
}

impl IdRange {
    /// A range with `min >= 1` (never root) and `min <= max`.
    pub fn new(min: u32, max: u32) -> Result<Self, String> {
        if min == 0 {
            return Err("the minimum id must be at least 1 (root may not own inboxes)".to_string());
        }
        if min > max {
            return Err(format!("the minimum id {min} is above the maximum {max}"));
        }
        Ok(Self { min, max })
    }

    /// Why `id` is not acceptable, if it is not.
    pub fn check(&self, id: u32) -> Result<(), String> {
        if RESERVED_IDS.contains(&id) {
            Err(format!("id {id} is reserved (nobody / (uid_t)-1)"))
        } else if id < self.min {
            Err(format!("id {id} is below the minimum {}", self.min))
        } else if id > self.max {
            Err(format!("id {id} is above the maximum {}", self.max))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_and_reserved_ids() {
        let r = IdRange::default();
        assert!(r.check(1000).is_ok());
        assert!(r.check(65533).is_ok());
        for bad in [0, 999, 65534, 65535, 70000, u32::MAX] {
            assert!(r.check(bad).is_err(), "{bad}");
        }
        // Reserved values stay refused even in a wide range.
        let wide = IdRange::new(1, u32::MAX).unwrap();
        assert!(wide.check(2_000_000).is_ok());
        for bad in RESERVED_IDS {
            assert!(wide.check(bad).unwrap_err().contains("reserved"), "{bad}");
        }
        assert!(IdRange::new(0, 10).is_err());
        assert!(IdRange::new(10, 9).is_err());
    }
}
