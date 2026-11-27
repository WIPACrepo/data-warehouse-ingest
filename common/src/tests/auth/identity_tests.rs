//! `Claims::posix_identity`: the inbox owner read from a token
//! (DESIGN_GOALS F11).

use crate::auth::{Claims, IdentityError};
use crate::models::InboxOwner;
use serde_json::{Value, json};

/// Claims parsed from JSON, as the validator produces them.
fn claims(extra: Value) -> Claims {
    let mut raw = json!({
        "sub": "s", "iss": "i", "aud": "barbican", "exp": 1, "iat": 0,
        "resource_access": null,
    });
    for (k, v) in extra.as_object().unwrap() {
        raw[k] = v.clone();
    }
    serde_json::from_value(raw).unwrap()
}

fn identity(extra: Value) -> Result<InboxOwner, IdentityError> {
    claims(extra).posix_identity("uidNumber", "gidNumber", crate::ids::IdRange::default())
}

#[test]
fn numbers_and_numeric_strings_are_accepted() {
    let expected = InboxOwner {
        username: "alice".into(),
        uid: 5001,
        gid: 5002,
    };
    assert_eq!(
        identity(json!({"preferred_username": "alice", "uidNumber": 5001, "gidNumber": 5002})),
        Ok(expected.clone())
    );
    // LDAP mappers often emit strings, sometimes as one-element lists.
    assert_eq!(
        identity(
            json!({"preferred_username": "alice", "uidNumber": "5001", "gidNumber": ["5002"]})
        ),
        Ok(expected)
    );
}

#[test]
fn claim_names_are_configurable() {
    let c = claims(json!({"preferred_username": "bob", "uid": 2000, "gid": 3000}));
    let ids = crate::ids::IdRange::default();
    assert_eq!(c.posix_identity("uid", "gid", ids).unwrap().uid, 2000);
    assert_eq!(
        c.posix_identity("uidNumber", "gid", ids),
        Err(IdentityError::MissingClaim("uidNumber".into()))
    );
}

#[test]
fn missing_or_empty_username_is_rejected() {
    assert_eq!(
        identity(json!({"uidNumber": 5001, "gidNumber": 5001})),
        Err(IdentityError::MissingUsername)
    );
    assert_eq!(
        identity(json!({"preferred_username": "  ", "uidNumber": 5001, "gidNumber": 5001})),
        Err(IdentityError::MissingUsername)
    );
}

#[test]
fn invalid_ids_are_rejected() {
    for bad in [
        json!(-1),
        json!(1.5),
        json!("12a"),
        json!(true),
        json!(4294967296u64),
        json!([1, 2]),
    ] {
        assert_eq!(
            identity(json!({"preferred_username": "a", "uidNumber": bad, "gidNumber": 5001})),
            Err(IdentityError::InvalidClaim("uidNumber".into())),
            "{bad}"
        );
    }
}

/// Root (0), system accounts, ids above the maximum and the reserved ids
/// (`nobody`, `(uid_t)-1`) can never own an inbox directory.
#[test]
fn ids_outside_the_range_are_rejected() {
    assert_eq!(
        identity(json!({"preferred_username": "a", "uidNumber": 0, "gidNumber": 5001})),
        Err(IdentityError::IdNotAllowed {
            claim: "uidNumber".into(),
            reason: "id 0 is below the minimum 1000".into(),
        })
    );
    for (uid, gid) in [
        (5001, 999),
        (70000, 5001),
        (65534, 5001),
        (5001, 4294967295u32),
    ] {
        assert!(
            matches!(
                identity(json!({"preferred_username": "a", "uidNumber": uid, "gidNumber": gid})),
                Err(IdentityError::IdNotAllowed { .. })
            ),
            "{uid}/{gid}"
        );
    }
}

/// Unknown claims survive a serialize/deserialize round trip (`extra`).
#[test]
fn extra_claims_round_trip() {
    let c = claims(json!({"preferred_username": "a", "uidNumber": 5001, "azp": "x"}));
    let back: Claims = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
    assert_eq!(back.preferred_username.as_deref(), Some("a"));
    assert_eq!(back.extra.get("uidNumber"), Some(&json!(5001)));
    assert_eq!(back.extra.get("azp"), Some(&json!("x")));
}
