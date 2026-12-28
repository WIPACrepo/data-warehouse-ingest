//! Tests for Claims structure

#[cfg(test)]
mod tests {
    use crate::auth::claims::{Claims, ResourceAccess};
    use std::collections::HashMap;

    fn create_test_claims(service: &str, roles: Vec<&str>) -> Claims {
        let mut resource_access = HashMap::new();
        resource_access.insert(
            service.to_string(),
            ResourceAccess {
                roles: roles.into_iter().map(|s| s.to_string()).collect(),
            },
        );

        Claims {
            sub: "test-user".to_string(),
            iss: "http://localhost:8080/auth/realms/data-warehouse".to_string(),
            aud: vec!["test-client".to_string()],
            exp: 9999999999,
            iat: 0,
            resource_access: Some(resource_access),
            ..Default::default()
        }
    }

    #[test]
    fn test_get_roles_returns_correct_roles() {
        let claims = create_test_claims("barbican", vec!["read", "write"]);
        assert_eq!(
            claims.get_roles("barbican"),
            vec!["read".to_string(), "write".to_string()]
        );
    }

    #[test]
    fn test_get_roles_returns_empty_for_unknown_service() {
        let claims = create_test_claims("barbican", vec!["read"]);
        assert!(claims.get_roles("unknown").is_empty());
    }

    #[test]
    fn test_has_role_returns_true_for_existing_role() {
        let claims = create_test_claims("barbican", vec!["read", "write"]);
        assert!(claims.has_role("barbican", "read"));
        assert!(claims.has_role("barbican", "write"));
    }

    #[test]
    fn test_has_role_returns_false_for_nonexistent_role() {
        let claims = create_test_claims("barbican", vec!["read"]);
        assert!(!claims.has_role("barbican", "write"));
    }

    #[test]
    fn test_is_admin_returns_true_for_admin_role() {
        let claims = create_test_claims("barbican", vec!["admin"]);
        assert!(claims.is_admin("barbican"));
    }

    #[test]
    fn test_is_admin_returns_false_without_admin_role() {
        let claims = create_test_claims("barbican", vec!["read", "write"]);
        assert!(!claims.is_admin("barbican"));
    }

    #[test]
    fn test_service_specific_roles() {
        let mut resource_access = HashMap::new();
        resource_access.insert(
            "barbican".to_string(),
            ResourceAccess {
                roles: vec!["read".to_string()],
            },
        );
        resource_access.insert(
            "citadel".to_string(),
            ResourceAccess {
                roles: vec!["write".to_string()],
            },
        );

        let claims = Claims {
            sub: "test-user".to_string(),
            iss: "http://localhost:8080/auth/realms/data-warehouse".to_string(),
            aud: vec!["test-client".to_string()],
            exp: 9999999999,
            iat: 0,
            resource_access: Some(resource_access),
            ..Default::default()
        };

        assert!(claims.has_role("barbican", "read"));
        assert!(!claims.has_role("barbican", "write"));
        assert!(claims.has_role("citadel", "write"));
        assert!(!claims.has_role("citadel", "read"));
    }

    #[test]
    fn test_claims_with_no_resource_access() {
        let claims = Claims {
            sub: "test-user".to_string(),
            iss: "http://localhost:8080/auth/realms/data-warehouse".to_string(),
            aud: vec!["test-client".to_string()],
            exp: 9999999999,
            iat: 0,
            resource_access: None,
            ..Default::default()
        };

        assert!(claims.get_roles("barbican").is_empty());
        assert!(!claims.has_role("barbican", "read"));
        assert!(!claims.is_admin("barbican"));
    }

    fn parse(aud: serde_json::Value) -> Result<Claims, serde_json::Error> {
        let mut raw = serde_json::json!({
            "sub": "s", "iss": "i", "exp": 1, "iat": 0,
            "resource_access": null
        });
        if !aud.is_null() {
            raw["aud"] = aud;
        }
        serde_json::from_value(raw)
    }

    /// `aud` may be a single string or a list.
    #[test]
    fn test_aud_string_or_list() {
        assert_eq!(
            parse(serde_json::json!("barbican")).unwrap().aud,
            vec!["barbican"]
        );
        assert_eq!(
            parse(serde_json::json!(["barbican", "account"]))
                .unwrap()
                .aud,
            vec!["barbican", "account"]
        );
    }

    /// `exp` and `iat` may have a fractional part, which is dropped.
    #[test]
    fn test_fractional_times_are_truncated() {
        let parse = |exp: &str, iat: &str| {
            serde_json::from_str::<Claims>(&format!(
                r#"{{"sub":"s","iss":"i","aud":"a","exp":{exp},"iat":{iat}}}"#
            ))
        };
        let claims = parse("1790000300.987", "1790000000.0").unwrap();
        assert_eq!((claims.exp, claims.iat), (1790000300, 1790000000));
        let claims = parse("1790000300", "1.79e9").unwrap();
        assert_eq!((claims.exp, claims.iat), (1790000300, 1790000000));

        for bad in ["-1", "-1.5", "1e300", "\"1790000300\"", "null"] {
            assert!(parse(bad, "0").is_err(), "exp {bad}");
            assert!(parse("1", bad).is_err(), "iat {bad}");
        }
    }

    /// `aud` is still required, and must be strings.
    #[test]
    fn test_aud_missing_or_wrong_type_rejected() {
        assert!(parse(serde_json::Value::Null).is_err());
        assert!(parse(serde_json::json!(42)).is_err());
        assert!(parse(serde_json::json!(["barbican", 1])).is_err());
    }
}
