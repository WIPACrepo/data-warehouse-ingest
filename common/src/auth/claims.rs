//! JWT Claims structure (generic, service-agnostic)

use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;

/// JWT claims structure (generic, works for any service)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub iss: String,
    /// Audiences. Keycloak sends a single string for one audience and a
    /// list for several (e.g. `["barbican", "account"]`); both are accepted
    ///. The validator has already checked that the
    /// expected client ID is among them.
    #[serde(deserialize_with = "one_or_many")]
    pub aud: Vec<String>,
    /// Expiry and issue time, in whole seconds since the epoch. Some issuers
    /// send a fractional part, which is dropped.
    #[serde(deserialize_with = "whole_seconds")]
    pub exp: usize,
    #[serde(deserialize_with = "whole_seconds")]
    pub iat: usize,
    pub resource_access: Option<HashMap<String, ResourceAccess>>,
    /// The user's login name. Identifies an inbox's owner (Barbican) and
    /// matches the user's POSIX account on the shared storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_username: Option<String>,
    /// Every other claim, kept so deployment-specific claims (e.g. the
    /// POSIX `uidNumber`/`gidNumber` from an LDAP mapper, whose names are
    /// configurable) can be read by name. See [`Claims::posix_identity`].
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Why a token cannot identify an inbox owner (see [`Claims::posix_identity`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityError {
    /// `preferred_username` is missing or empty.
    #[error("token has no preferred_username")]
    MissingUsername,
    /// The named uid/gid claim is missing.
    #[error("token has no '{0}' claim")]
    MissingClaim(String),
    /// The named claim is not a non-negative integer (number or numeric string).
    #[error("token claim '{0}' is not a valid numeric id")]
    InvalidClaim(String),
    /// The id is outside the accepted range or reserved
    /// (`crate::ids::IdRange`; this also rejects root, 0).
    #[error("token claim '{claim}': {reason}")]
    IdNotAllowed { claim: String, reason: String },
}

/// Deserialize a JWT claim that may be a single string or a list of strings.
fn one_or_many<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(aud) => vec![aud],
        OneOrMany::Many(auds) => auds,
    })
}

/// Deserialize a JWT time (`NumericDate`, RFC 7519), which may be an integer
/// or a float, as whole seconds. The fractional part is dropped.
pub(super) fn whole_seconds<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Seconds {
        Int(usize),
        Float(f64),
    }
    match Seconds::deserialize(deserializer)? {
        Seconds::Int(secs) => Ok(secs),
        Seconds::Float(secs) if (0.0..usize::MAX as f64).contains(&secs) => Ok(secs as usize),
        Seconds::Float(secs) => Err(serde::de::Error::custom(format!(
            "time out of range: {secs}"
        ))),
    }
}

/// Resource access information from JWT claims
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceAccess {
    pub roles: Vec<String>,
}

impl Claims {
    /// Extract roles for a specific service (e.g., "barbican" or "citadel")
    pub fn get_roles(&self, service: &str) -> Vec<String> {
        self.resource_access
            .as_ref()
            .and_then(|ra| ra.get(service))
            .map(|ra| ra.roles.clone())
            .unwrap_or_default()
    }

    /// Check if claims contain a specific role for a service
    /// Iterates the resource-access entries without cloning (no allocation).
    pub fn has_role(&self, service: &str, role: &str) -> bool {
        self.resource_access
            .as_ref()
            .and_then(|ra| ra.get(service))
            .map(|ra| ra.roles.iter().any(|r| r == role))
            .unwrap_or(false)
    }

    /// Check if claims have the admin role for a service. Admin passes
    /// every route of the service ([`crate::auth::roles`]).
    pub fn is_admin(&self, service: &str) -> bool {
        self.has_role(service, crate::auth::roles::ADMIN)
    }

    /// The token's user as an inbox owner: `preferred_username` plus the
    /// numeric uid/gid read from the claims named `uid_claim`/`gid_claim`.
    ///
    /// Ids may be JSON numbers or numeric strings (LDAP mappers often emit
    /// strings). Ids outside `ids` or reserved (`crate::ids`) are rejected,
    /// so a token can never make root (0), a system account, `nobody` or
    /// `(uid_t)-1` the owner of an inbox directory.
    pub fn posix_identity(
        &self,
        uid_claim: &str,
        gid_claim: &str,
        ids: crate::ids::IdRange,
    ) -> Result<crate::models::InboxOwner, IdentityError> {
        let username = self
            .preferred_username
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .ok_or(IdentityError::MissingUsername)?
            .to_string();
        let uid = self.numeric_claim(uid_claim, ids)?;
        let gid = self.numeric_claim(gid_claim, ids)?;
        Ok(crate::models::InboxOwner { username, uid, gid })
    }

    /// Read claim `name` as a `u32` id accepted by `ids`.
    fn numeric_claim(&self, name: &str, ids: crate::ids::IdRange) -> Result<u32, IdentityError> {
        let value = self
            .extra
            .get(name)
            .ok_or_else(|| IdentityError::MissingClaim(name.to_string()))?;
        let id = match value {
            serde_json::Value::Number(n) => n.as_u64(),
            serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
            // Some mappers emit a single-valued attribute as a list.
            serde_json::Value::Array(items) if items.len() == 1 => match &items[0] {
                serde_json::Value::Number(n) => n.as_u64(),
                serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
                _ => None,
            },
            _ => None,
        }
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| IdentityError::InvalidClaim(name.to_string()))?;
        ids.check(id)
            .map_err(|reason| IdentityError::IdNotAllowed {
                claim: name.to_string(),
                reason,
            })?;
        Ok(id)
    }
}
