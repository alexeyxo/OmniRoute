use super::*;

fn exists(db: &Connection, table: &str, column: &str, id: &str) -> Result<bool> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM {table} WHERE {column}=?)"
        ))?
        .query_row([id], |r| r.get(0))?)
}
pub(super) fn check(db: &Connection, policy: &Value) -> Result<Vec<Value>> {
    let mut issues = vec![];
    let mut add = |path: String, code: &str, message: String, blocking: bool, id: &str| {
        issues.push(
            json!({"path":path,"code":code,"message":message,"blocking":blocking,"value":id}),
        );
    };
    let key = &policy["key"];
    let related = &policy["related"];
    for field in ["allowedConnections", "preferredConnections"] {
        for (i, value) in key[field].as_array().unwrap().iter().enumerate() {
            let id = value.as_str().unwrap();
            if !exists(db, "provider_connections", "id", id)? {
                let message = if field == "allowedConnections" {
                    format!(
                        "Connection {id} no longer exists. It stays in the allow-list (narrowing only); remove it explicitly. Removing every entry makes the key unrestricted."
                    )
                } else {
                    format!("Preferred connection {id} no longer exists; it is kept until removed.")
                };
                add(
                    format!("key.{field}.{i}"),
                    "CONNECTION_NOT_FOUND",
                    message,
                    false,
                    id,
                );
            }
        }
    }
    for (i, v) in related["autoCandidateOverrides"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let id = v["connectionId"].as_str().unwrap();
        if !exists(db, "provider_connections", "id", id)? {
            add(
                format!("related.autoCandidateOverrides.{i}.connectionId"),
                "CONNECTION_NOT_FOUND",
                format!("Connection {id} no longer exists; the override is kept as configured."),
                false,
                id,
            );
        }
    }
    for (i, v) in key["allowedCombos"].as_array().unwrap().iter().enumerate() {
        let id = v.as_str().unwrap();
        if !id.contains(['*', '?', '[', ']']) && !exists(db, "combos", "name", id)? {
            add(
                format!("key.allowedCombos.{i}"),
                "COMBO_NOT_FOUND",
                format!(
                    "No combo is named \"{id}\" now. The rule is kept (it may name a routing rule or a removed combo)."
                ),
                false,
                id,
            );
        }
    }
    for (i, v) in key["allowedQuotas"].as_array().unwrap().iter().enumerate() {
        let id = v.as_str().unwrap();
        if !exists(db, "quota_pools", "id", id)? {
            add(
                format!("key.allowedQuotas.{i}"),
                "QUOTA_POOL_NOT_FOUND",
                format!(
                    "Quota pool {id} no longer exists; it stays in the restriction until removed."
                ),
                false,
                id,
            );
        }
    }
    if let Some(id) = key["proxyId"].as_str()
        && !exists(db, "proxy_registry", "id", id)?
    {
        add(
            "key.proxyId".into(),
            "PROXY_NOT_FOUND",
            format!(
                "Proxy {id} no longer exists. Choose another proxy or clear it explicitly; without it traffic would not use the configured egress."
            ),
            true,
            id,
        );
    }
    for (i, v) in related["groupIds"].as_array().unwrap().iter().enumerate() {
        let id = v.as_str().unwrap();
        match db
            .query_row("SELECT is_active FROM key_groups WHERE id=?", [id], |r| {
                r.get::<_, bool>(0)
            })
            .optional()?
        {
            None => add(
                format!("related.groupIds.{i}"),
                "GROUP_NOT_FOUND",
                format!(
                    "Key group {id} no longer exists. Its permissions could have restricted the key; remove the membership explicitly or pick another group."
                ),
                true,
                id,
            ),
            Some(false) => add(
                format!("related.groupIds.{i}"),
                "GROUP_INACTIVE",
                format!("Key group {id} is inactive; the membership is kept."),
                false,
                id,
            ),
            _ => {}
        }
    }
    for (i, rule) in related["reasoningRules"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        for (field, label) in [
            ("comboId", "Combo"),
            ("targetComboId", "Target combo"),
            ("connectionId", "Connection"),
        ] {
            let Some(id) = rule[field].as_str() else {
                continue;
            };
            let (table, code) = if field == "connectionId" {
                ("provider_connections", "REASONING_CONNECTION_NOT_FOUND")
            } else {
                ("combos", "REASONING_COMBO_NOT_FOUND")
            };
            if !exists(db, table, "id", id)? {
                add(
                    format!("related.reasoningRules.{i}.{field}"),
                    code,
                    format!("{label} {id} no longer exists; edit or remove this reasoning rule."),
                    true,
                    id,
                );
            }
        }
    }
    Ok(issues)
}
