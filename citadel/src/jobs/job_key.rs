//! Per-job callback keys and request signatures (DESIGN_GOALS DD-33).
//!
//! A job pod proves **which job it is** with a key only that job has:
//!
//! ```text
//! job_key   = hex(HMAC-SHA256(master, "citadel job key v1\0" || job_id))
//! signature = "v1=" || hex(HMAC-SHA256(job_key, "v1\n" || METHOD || "\n" || PATH || "\n" || hex(SHA-256(body))))
//! ```
//!
//! - `master` is Citadel's callback secret (`CITADEL_JOB_CALLBACK_SECRET_FILE`).
//!   It never leaves Citadel: the executor hands each job only its own
//!   `job_key` (Kubernetes: a per-job Secret).
//! - The job sends `signature` in [`SIGNATURE_HEADER`]. Citadel reads
//!   `job_id` from the body, derives that job's key and checks the signature
//!   over the exact bytes received. A job therefore cannot act for another
//!   job (it lacks that job's key), and `job_id`, `timestamp` and `nonce`
//!   (all in the body) cannot be changed without breaking the signature.
//! - Replays of an exact request are stopped by the existing timestamp
//!   window and single-use nonce.
//!
//! The `"v1"` labels allow a future change of either derivation.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Request header carrying the signature.
pub const SIGNATURE_HEADER: &str = "X-Citadel-Signature";
/// Prefix of the header value for the current scheme.
const SIGNATURE_PREFIX: &str = "v1=";
/// Domain separation for key derivation.
const KEY_LABEL: &[u8] = b"citadel job key v1\0";

fn mac(key: &[u8]) -> HmacSha256 {
    // HMAC accepts keys of any length; this cannot fail.
    HmacSha256::new_from_slice(key).expect("HMAC accepts any key length")
}

/// The key of job `job_id` under `master` (lowercase hex, 64 characters).
pub fn derive_job_key(master: &str, job_id: &str) -> String {
    let mut m = mac(master.as_bytes());
    m.update(KEY_LABEL);
    m.update(job_id.as_bytes());
    hex::encode(m.finalize().into_bytes())
}

/// The bytes that are signed for one request.
fn signing_input(method: &str, path: &str, body: &[u8]) -> Vec<u8> {
    let body_hash = hex::encode(Sha256::digest(body));
    format!(
        "v1\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        path,
        body_hash
    )
    .into_bytes()
}

/// The [`SIGNATURE_HEADER`] value for a request (`v1=<hex>`).
pub fn sign_request(job_key: &str, method: &str, path: &str, body: &[u8]) -> String {
    let mut m = mac(job_key.as_bytes());
    m.update(&signing_input(method, path, body));
    format!(
        "{SIGNATURE_PREFIX}{}",
        hex::encode(m.finalize().into_bytes())
    )
}

/// Whether `header` is a valid signature of the request under `job_key`.
/// The comparison is constant-time (`Mac::verify_slice`).
pub fn verify_request(job_key: &str, method: &str, path: &str, body: &[u8], header: &str) -> bool {
    let Some(hex_sig) = header.trim().strip_prefix(SIGNATURE_PREFIX) else {
        return false;
    };
    let Ok(sig) = hex::decode(hex_sig) else {
        return false;
    };
    let mut m = mac(job_key.as_bytes());
    m.update(&signing_input(method, path, body));
    m.verify_slice(&sig).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &[u8] = br#"{"job_id":"j1","status":"completed","nonce":"n"}"#;
    const PATH: &str = "/api/v1/job/callback";

    /// Keys are deterministic, 64 hex characters, and differ per job and
    /// per master.
    #[test]
    fn derive_is_deterministic_and_separated() {
        let k = derive_job_key("master", "j1");
        assert_eq!(k, derive_job_key("master", "j1"));
        assert_eq!(k.len(), 64);
        assert!(k.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(k, derive_job_key("master", "j2"));
        assert_ne!(k, derive_job_key("other", "j1"));
        // The label separates "m" + "aster..." style ambiguities.
        assert_ne!(derive_job_key("", "j1"), derive_job_key("j1", ""));
    }

    #[test]
    fn signature_round_trip() {
        let key = derive_job_key("master", "j1");
        let sig = sign_request(&key, "POST", PATH, BODY);
        assert!(sig.starts_with("v1="));
        assert!(verify_request(&key, "POST", PATH, BODY, &sig));
        assert!(verify_request(
            &key,
            "post",
            PATH,
            BODY,
            &format!(" {sig} ")
        ));
    }

    /// Any change to key, method, path or body breaks the signature; so do
    /// malformed headers.
    #[test]
    fn tampering_is_rejected() {
        let key = derive_job_key("master", "j1");
        let sig = sign_request(&key, "POST", PATH, BODY);
        let other_key = derive_job_key("master", "j2");
        assert!(!verify_request(&other_key, "POST", PATH, BODY, &sig));
        assert!(!verify_request(&key, "PUT", PATH, BODY, &sig));
        assert!(!verify_request(
            &key,
            "POST",
            "/api/v1/job/progress",
            BODY,
            &sig
        ));
        let mut body = BODY.to_vec();
        body[10] ^= 1;
        assert!(!verify_request(&key, "POST", PATH, &body, &sig));
        for bad in [
            "",
            "v1=",
            "v1=zz",
            "v2=00",
            &sig[3..],
            &sig[..sig.len() - 2],
        ] {
            assert!(!verify_request(&key, "POST", PATH, BODY, bad), "{bad:?}");
        }
    }
}
