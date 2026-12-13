use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    path: String,
    values: Vec<String>,
}
impl Claim {
    fn valid(&self) -> bool {
        let segment = |s: &str| {
            !matches!(s, "__proto__" | "prototype" | "constructor")
                && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        };
        self.path.len() <= 200
            && self.path.split('.').count() <= 8
            && self.path.split('.').all(segment)
            && (1..=50).contains(&self.values.len())
            && self
                .values
                .iter()
                .all(|s| (1..=200).contains(&s.encode_utf16().count()))
    }
    fn matches(&self, payload: &Value) -> bool {
        let Some(roles) = self
            .path
            .split('.')
            .try_fold(payload, |v, k| v.as_object()?.get(k))
            .and_then(Value::as_array)
        else {
            return false;
        };
        roles.iter().all(Value::is_string)
            && self
                .values
                .iter()
                .any(|v| roles.iter().any(|role| role == v))
    }
}

pub(crate) struct Policy {
    subjects: Vec<String>,
    claim: Option<Claim>,
}
pub(crate) fn policy(s: &Settings) -> Result<Policy, (&'static str, &'static str)> {
    let subjects: Vec<_> = s
        .get("oidcAllowedSubjects")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .collect();
    let claim = if let Some(raw) = s.get("oidcAdmissionClaim").filter(|v| !v.is_null()) {
        Some(
            serde_json::from_value::<Claim>(raw.clone())
                .ok()
                .filter(Claim::valid)
                .ok_or((
                    "OIDC_ADMISSION_CLAIM_INVALID",
                    "Invalid OIDC admission claim policy",
                ))?,
        )
    } else {
        None
    };
    if subjects.is_empty() && claim.is_none() {
        return Err((
            "OIDC_ALLOWED_SUBJECTS_REQUIRED",
            "OIDC requires at least one allowed subject/email or an admission claim policy",
        ));
    }
    Ok(Policy { subjects, claim })
}

impl Policy {
    pub(super) fn admit(&self, payload: &Value) -> Result<(), &'static str> {
        let email = payload["email"]
            .as_str()
            .filter(|_| payload["email_verified"] == true)
            .map(str::to_lowercase);
        if !self.subjects.is_empty()
            && !self.subjects.iter().any(|s| {
                payload["sub"] == *s || email.as_ref().is_some_and(|e| *e == s.to_lowercase())
            })
        {
            return Err("subject_not_allowed");
        }
        if self.claim.as_ref().is_some_and(|p| !p.matches(payload)) {
            return Err("role_not_allowed");
        }
        Ok(())
    }
}
