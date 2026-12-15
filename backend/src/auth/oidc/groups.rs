//! Reject configurations that cannot map a federated identity to an active key group.
use super::*;

pub(crate) fn validate_groups(
    db: &Connection,
    old: &Settings,
    patch: &Settings,
) -> Result<Option<Response>> {
    let pick = |key: &str| {
        patch
            .get(key)
            .or_else(|| old.get(key))
            .unwrap_or(&Value::Null)
    };
    let text = |key: &str| pick(key).as_str().unwrap_or_default().trim();
    let mut policies = Vec::new();
    let reject = |code: &str, message: &str| {
        Ok(Some(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"code":code,"message":message}})),
            )
                .into_response(),
        ))
    };
    if patch.get("entraSsoEnabled") == Some(&Value::Bool(true)) {
        if text("entraTenantId").is_empty() || text("entraApiAudience").is_empty() {
            return reject(
                "ENTRA_SSO_INCOMPLETE",
                "entraTenantId and entraApiAudience are required when entraSsoEnabled is true",
            );
        }
        policies.push((
            "ENTRA_SSO",
            "entraGroupMappings",
            "entraDefaultKeyGroupId",
            "entraSsoEnabled",
            "NO_GROUP_POLICY",
        ));
    }
    if patch.keys().any(|k| k.starts_with("oidcInference")) && pick("oidcInferenceEnabled") == true
    {
        if !text("oidcInferenceIssuer")
            .trim_end_matches('/')
            .starts_with("https://")
            || text("oidcInferenceAudience").is_empty()
        {
            return reject(
                "OIDC_INFERENCE_INCOMPLETE",
                "oidcInferenceIssuer (https URL) and oidcInferenceAudience are required when oidcInferenceEnabled is true",
            );
        }
        policies.push((
            "OIDC_INFERENCE",
            "oidcInferenceRoleMappings",
            "oidcInferenceDefaultKeyGroupId",
            "oidcInferenceEnabled",
            "NO_ROLE_POLICY",
        ));
    }
    for (name, mappings, default, enabled, missing) in policies {
        let mut ids = pick(mappings)
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["keyGroupId"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        if !text(default).is_empty() {
            ids.push(text(default));
        }
        if ids.is_empty() {
            return reject(
                &format!("{name}_{missing}"),
                &format!(
                    "Configure at least one {mappings} entry or an {default} when {enabled} is true, otherwise every SSO user is denied"
                ),
            );
        }
        let mut unknown = Vec::new();
        let mut query = db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM key_groups WHERE id=? AND is_active=1)")?;
        for id in ids {
            if !query.query_row([id], |r| r.get::<_, bool>(0))? && !unknown.contains(&id) {
                unknown.push(id);
            }
        }
        if !unknown.is_empty() {
            return reject(
                &format!("{name}_UNKNOWN_KEY_GROUP"),
                &format!(
                    "{mappings}/{default} reference key groups that do not exist or are inactive: {}",
                    unknown.join(", ")
                ),
            );
        }
    }
    Ok(None)
}
