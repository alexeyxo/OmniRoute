use super::*;
const VERSION: &str = "omniroute-combos-v1";
const FIELDS: &[&str] = &[
    "name",
    "description",
    "displayName",
    "models",
    "strategy",
    "config",
    "universal_handoff",
    "universalHandoff",
    "allowedProviders",
    "allowedModelFamilies",
    "system_message",
    "tool_filter_regex",
    "context_cache_protection",
    "context_length",
    "dimensions",
];

fn scrub(v: &mut Value) {
    static CREDENTIAL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^((x[_-])?api[_-]?key|secret|client[_-]?secret|passw(or)?d|(proxy[_-]?)?authorization|(set[_-]?)?cookie|private[_-]?key|((access|refresh|bearer|session|auth|id)[_-]?)?token)$").unwrap()
    });
    match v {
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::Object(fields) => {
            fields.retain(|k, _| !CREDENTIAL.is_match(k));
            fields.values_mut().for_each(scrub)
        }
        _ => (),
    }
}
fn portable_steps(v: &mut Value) {
    if let Some(models) = v.as_array_mut() {
        for m in models {
            if m["kind"] == "provider-wildcard" {
                let p = m["providerId"].as_str().unwrap_or_default();
                let pattern = m["modelPattern"].as_str().unwrap_or("*");
                let mut converted = json!({"model":format!("{p}/{pattern}"),"providerId":p});
                for field in ["weight", "label", "schedule"] {
                    if let Some(val) = m.get(field) {
                        converted[field] = val.clone()
                    }
                }
                *m = converted;
            } else if let Some(obj) = m.as_object_mut() {
                for k in ["connectionId", "allowedConnectionIds", "id"] {
                    obj.remove(k);
                }
            }
        }
    }
}
fn portable(v: &Value) -> Value {
    let mut out = json!({});
    for &k in FIELDS {
        if !v[k].is_null() {
            out[k] = v[k].clone()
        }
    }
    if let Some(models) = out.get_mut("models") {
        portable_steps(models)
    }
    if let Some(config) = out.get_mut("config") {
        scrub(config);
        if let Some(targets) = config.pointer_mut("/shadowRouting/targets") {
            portable_steps(targets)
        }
    }
    out
}
pub(super) fn export(db: &Connection) -> Result<Response> {
    let hide = dashboard::values(db, "settings")?.get("hidePaidModels") == Some(&json!(true));
    let mut combos = vec![];
    for mut v in rows(db)? {
        if v["isHidden"] == true {
            continue;
        }
        if hide && let Some(models) = v["models"].as_array_mut() {
            models.retain(|m| {
                let (Some(p), Some(model)) = (m["providerId"].as_str(), m["model"].as_str()) else {
                    return true;
                };
                providers::inbox::free(
                    p,
                    model.strip_prefix(&format!("{p}/")).unwrap_or(model),
                    &Value::Null,
                )
            })
        }
        combos.push(portable(&v));
    }
    let stamp = now();
    let filename = format!(
        "attachment; filename=\"omniroute-combos-{}.json\"",
        stamp.replace([':', '.'], "-")
    );
    let payload = json!({"_meta":{"version":VERSION,"exportedAt":stamp},"combos":combos});
    Ok((
        [
            (header::CONTENT_TYPE, "application/json".to_owned()),
            (header::CONTENT_DISPOSITION, filename),
        ],
        serde_json::to_string_pretty(&payload)?,
    )
        .into_response())
}
fn invalid(code: &str, message: impl ToString) -> Response {
    reply(
        400,
        json!({"error":{"code":code,"message":message.to_string()}}),
    )
}
fn message(issue: &Value) -> String {
    let field = issue["field"].as_str().unwrap_or("");
    let msg = issue["message"].as_str().unwrap_or_default();
    if field.is_empty() {
        msg.into()
    } else {
        format!("{field}: {msg}")
    }
}
fn envelope(body: &Value) -> Vec<Value> {
    let mut errors = vec![];
    let mut check = |key: &str, s: Value, value: Option<&Value>| {
        if let Err(msg) = validation::field(&s, value) {
            errors.push(validate::detail(key, &msg))
        }
    };
    if !body.is_object() {
        check("", json!({"type":"object"}), Some(body));
        return errors;
    }
    if let Some(meta) = body.get("_meta").filter(|m| !m.is_object()) {
        check("_meta", json!({"type":"object"}), Some(meta))
    }
    if let Some(mode) = body.get("mode") {
        check("mode", json!({"enum":["merge","replace"]}), Some(mode))
    }
    check(
        "combos",
        json!({"type":"array","maxItems":500}),
        body.get("combos"),
    );
    if body["_meta"].is_object() && body["_meta"]["version"] != VERSION {
        errors.insert(
            0,
            validate::detail(
                "_meta.version",
                &format!("Invalid input: expected \"{VERSION}\""),
            ),
        );
    }
    if body["combos"] == json!([]) {
        errors.push(validate::detail("combos", "at least one combo is required"))
    }
    errors
}
fn revoke(db: &Connection, removed: &HashSet<String>) -> Result<()> {
    if removed.is_empty() {
        return Ok(());
    }
    let mut stmt =
        db.prepare("SELECT id,allowed_combos FROM api_keys WHERE allowed_combos IS NOT NULL")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, raw) in rows {
        let Ok(mut grants) = serde_json::from_str::<Vec<Value>>(&raw) else {
            continue;
        };
        let n = grants.len();
        grants.retain(|rule| {
            rule.as_str().is_none_or(|s| {
                s == "combo/*" || !removed.contains(&keys::combo_name(s).to_lowercase())
            })
        });
        if grants.len() != n {
            db.execute(
                "UPDATE api_keys SET allowed_combos=? WHERE id=?",
                params![serde_json::to_string(&grants)?, id],
            )?;
        }
    }
    Ok(())
}
pub(super) fn import(db: &Connection, body: Option<Value>) -> Result<Response> {
    let Some(body) = body else {
        return Ok(invalid("COMBO_001", "Invalid JSON body"));
    };
    let details = envelope(&body);
    if let Some(first) = details.first() {
        return Ok(reply(
            400,
            json!({"error":{"message":message(first),"details":details}}),
        ));
    }
    let replace = body["mode"] == "replace";
    let mut all = rows(db)?;
    let mut removed = vec![];
    if replace {
        all.retain(|v| {
            if v["isHidden"] == true {
                true
            } else {
                removed.push(v.clone());
                false
            }
        });
    }
    let mut names: HashSet<String> = all
        .iter()
        .filter_map(|v| v["name"].as_str().map(String::from))
        .collect();
    let mut seen = HashSet::new();
    let mut create = vec![];
    let mut skipped = vec![];
    for (i, raw) in items(&body["combos"]).iter().enumerate() {
        let entry = match validate::parse("create", &portable(raw)) {
            Ok(v) => v,
            Err(issues) => {
                let suffix = raw["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" \"{}\"", s.chars().take(100).collect::<String>()))
                    .unwrap_or_default();
                return Ok(invalid(
                    "COMBO_002",
                    format!("Invalid combo #{}{suffix}: {}", i + 1, message(&issues[0])),
                ));
            }
        };
        let name = entry["name"].as_str().unwrap().to_owned();
        if !seen.insert(name.clone()) {
            return Ok(invalid(
                "COMBO_004",
                format!("Duplicate combo name \"{name}\" in file"),
            ));
        }
        if names.insert(name.clone()) {
            create.push(entry)
        } else {
            skipped.push(name)
        }
    }
    for v in &mut create {
        steps::normalize(v, &names);
        if !steps::tiers(v).is_empty() {
            return Ok(invalid(
                "COMBO_003",
                format!("Invalid combo {}: Invalid composite tiers", v["name"]),
            ));
        }
    }
    let graph = steps::graph(all.iter().chain(create.iter()));
    let providers = db
        .prepare("SELECT DISTINCT provider FROM provider_connections")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let mut warnings = vec![];
    let mut warned = HashSet::new();
    for v in &create {
        if let Err(msg) = steps::check_graph(v, &graph) {
            return Ok(invalid(
                "COMBO_005",
                format!("Invalid combo {}: {msg}", v["name"]),
            ));
        }
        for step in items(&v["models"]) {
            let warning =
                if let Some(name) = step["comboName"].as_str().filter(|s| !names.contains(*s)) {
                    format!("combo {}: references unknown combo \"{name}\"", v["name"])
                } else if let Some(p) = step["providerId"].as_str() {
                    let resolved = SPEC["aliases"][p].as_str().unwrap_or(p);
                    if providers.contains(p)
                        || providers.contains(resolved)
                        || items(&SPEC["noAuth"])
                            .iter()
                            .any(|q| q == p || q == resolved)
                    {
                        continue;
                    }
                    format!(
                        "combo {}: no connection configured for provider \"{p}\"",
                        v["name"]
                    )
                } else {
                    continue;
                };
            if warned.insert(warning.clone()) {
                warnings.push(warning)
            }
        }
    }
    let retained: HashSet<_> = names.iter().map(|n| n.to_lowercase()).collect();
    let mut dropped = HashSet::new();
    for v in &removed {
        let id = v["id"].as_str();
        let name = v["name"].as_str().unwrap_or_default();
        db.execute("DELETE FROM combos WHERE id=?", [id])?;
        db.execute(
            "DELETE FROM proxy_assignments WHERE scope='combo' AND scope_id=?",
            [id],
        )?;
        db.execute(
            "DELETE FROM key_value WHERE namespace='lkgp' AND instr(key,?||':')=1",
            [name],
        )?;
        if !retained.contains(&name.to_lowercase()) {
            dropped.insert(name.to_lowercase());
        }
    }
    let mut created = vec![];
    for v in create {
        if let Some(e) = steps::invariant(&v) {
            // The reference error sanitizer redacts absolute paths, including bare targets.
            let message = e
                .split_once("(/")
                .map(|(prefix, _)| format!("{prefix}(<path>"))
                .unwrap_or(e);
            return Ok(invalid("COMBO_008", message));
        }
        created.push(insert(db, v)?["name"].clone())
    }
    revoke(db, &dropped)?;
    Ok(reply(
        200,
        json!({"mode":if replace{"replace"}else{"merge"},"created":created,"skipped":skipped,"removed":removed.len(),"warnings":warnings}),
    ))
}
