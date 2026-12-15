use super::*;
use chrono::DateTime;
use rusqlite::types::ValueRef;
use std::collections::HashMap;

fn flag(v: &Value, default: bool) -> bool {
    if default {
        !(v == false || v == 0 || v == "0")
    } else {
        v == true || v == 1 || v == "1"
    }
}
fn decode(spec: &Value, raw: &Value) -> Option<Value> {
    let field = spec["field"].as_str()?;
    let v = &raw[spec["column"].as_str()?];
    let text = v.as_str().unwrap_or("").trim();
    let empty = v.is_null() || v.is_string() && text.is_empty();
    let parsed = || {
        if v.is_string() {
            serde_json::from_str::<Value>(text).ok()
        } else {
            Some(v.clone())
        }
    };
    let number = || {
        v.as_f64()
            .or_else(|| text.parse::<f64>().ok())
            .filter(|n| n.is_finite())
    };
    Some(match spec["kind"].as_str()? {
        "boolTrue" => json!(flag(v, true)),
        "boolFalse" => json!(flag(v, false)),
        "modelAccessMode" => json!(if v == "restricted" {
            "restricted"
        } else {
            "all"
        }),
        "list" | "combos" => {
            let array = if empty { Value::Null } else { parsed()? };
            if array.is_null() {
                if field == "allowedCombos" {
                    json!(["combo/*"])
                } else {
                    json!([])
                }
            } else if array.as_array()?.iter().all(Value::is_string) {
                array
            } else {
                return None;
            }
        }
        "schedule" if !empty => {
            let s = parsed()?;
            let days = s["days"].as_array()?;
            if !days.iter().all(|d| d.as_u64().is_some_and(|n| n <= 6)) {
                return None;
            }
            json!({"enabled":s["enabled"].as_bool()?,"from":s["from"].as_str()?,"until":s["until"].as_str()?,"days":days,"tz":s["tz"].as_str()?})
        }
        "rateLimits" if !empty => {
            let list = parsed()?;
            if list.is_null() {
                return Some(Value::Null);
            }
            let mut out = vec![];
            for item in list.as_array()? {
                if !item["limit"].is_number() || !item["window"].is_number() {
                    return None;
                }
                out.push(json!({"limit":item["limit"],"window":item["window"]}));
            }
            Value::Array(out)
        }
        "nullableInt" if !empty => json!(number()?),
        "int0" => json!(if empty { 0. } else { number()?.max(0.) }),
        "nullablePositive" => json!(number().filter(|n| *n > 0.)),
        "nullableString" if !text.is_empty() => json!(text),
        "enum" if spec["values"].as_array()?.contains(v) => v.clone(),
        "enum" => spec["fallback"].clone(),
        _ => Value::Null,
    })
}
fn warning(code: &str, text: &str, ack: bool) -> Value {
    json!({"code":code,"message":text,"requiresAcknowledgement":ack})
}
fn count(db: &Connection, table: &str, id: &str) -> Result<u64> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=? AND type='table')",
        [table],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(0);
    }
    let suffix = if table == "api_key_billing_team_history" {
        " AND valid_to IS NULL"
    } else {
        ""
    };
    Ok(db.query_row(
        &format!("SELECT count(*) FROM {table} WHERE api_key_id=?{suffix}"),
        [id],
        |r| r.get(0),
    )?)
}
fn lifecycle(raw: &Value, key: &mut Value, warnings: &mut Vec<Value>) -> Value {
    if raw["revoked_at"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        warnings.push(warning("KEY_REVOKED","The source key is revoked. The template will not carry the revocation; keys created from it start usable.",true));
    }
    if key["isActive"] == false {
        warnings.push(warning("KEY_DISABLED","The source key is disabled. The template is normalized to active; switch it off in the editor to keep new keys disabled.",true));
        key["isActive"] = json!(true);
    }
    if key["isBanned"] == true {
        warnings.push(warning(
            "KEY_BANNED",
            "The source key is banned. The template is normalized to not banned.",
            true,
        ));
        key["isBanned"] = json!(false);
    }
    if !raw["expires_at"].is_null() {
        let time = |v: &Value| {
            DateTime::parse_from_rfc3339(v.as_str()?)
                .ok()
                .map(|d| d.timestamp_millis())
        };
        let expiry = time(&raw["expires_at"]);
        if expiry.is_some_and(|t| t <= Utc::now().timestamp_millis()) {
            warnings.push(warning(
                "KEY_EXPIRED",
                "The source key has expired. Keys created from the template get a fresh lifetime.",
                true,
            ));
        }
        if let Some((end, start)) = expiry.zip(time(&raw["created_at"]))
            && end - start >= 500
        {
            let ttl = (end - start + 500) / 1000;
            warnings.push(warning(
                "EXPIRY_CONVERTED_TO_RELATIVE",
                &format!(
                    "The fixed expiry date becomes a lifetime of {ttl} seconds from creation."
                ),
                false,
            ));
            return json!({"mode":"relative","ttlSeconds":ttl});
        }
        warnings.push(warning("EXPIRY_NOT_DERIVABLE","The source expiry cannot be expressed as a lifetime. The template has no expiry; set one in the editor if needed.",true));
    }
    json!({"mode":"none"})
}
fn excluded(
    db: &Connection,
    id: &str,
    source: &Value,
    grouped: bool,
    warnings: &mut Vec<Value>,
) -> Result<()> {
    if source
        .as_str()
        .is_some_and(|s| !s.trim().is_empty() && s != "manual")
        || count(db, "sso_identities", id)? > 0
    {
        warnings.push(warning("SSO_IDENTITY_EXCLUDED","The source key is bound to an SSO identity. The identity is never captured; group memberships the identity provider maintains are captured as static memberships.",true));
    }
    let n = count(db, "quota_allocations", id)? + count(db, "quota_allocation_model_caps", id)?;
    if n > 0 {
        warnings.push(warning("WEIGHTED_ALLOCATION_EXCLUDED",&format!("The source key holds {n} weighted quota pool allocation or cap row(s). They are shared pool settings and are not captured; pool weights stay unchanged."),true));
    }
    let n = count(db, "api_key_context_sources", id)?;
    if n > 0 {
        warnings.push(warning("CONTEXT_SOURCES_EXCLUDED",&format!("The source key has {n} context source(s). They carry credentials and are never captured."),true));
    }
    if count(db, "api_key_billing_team_history", id)? > 0 {
        warnings.push(warning("BILLING_TEAM_EXCLUDED","The source key is assigned to a billing team. Billing assignment history is not captured; assign the team after creating a key.",true));
    }
    if grouped {
        warnings.push(warning("GROUP_POLICY_SHARED","Group memberships are captured. Group permissions are shared: later group edits affect every member key.",false));
    }
    Ok(())
}

// Only explicitly classified configuration fields enter the output. Unknown
// non-default columns must stop capture rather than silently weaken a policy.
fn read(
    db: &Connection,
    id: &str,
    table: &str,
    key: &str,
    fields: &[&str],
    ignored: &[&str],
    problems: &mut Vec<Value>,
) -> Result<Vec<Value>> {
    let defaults = db
        .prepare("SELECT name,dflt_value FROM pragma_table_info(?)")?
        .query_map([table], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let order = if table == "reasoning_routing_rules" {
        "priority DESC,rowid"
    } else {
        "rowid"
    };
    let mut stmt = db.prepare(&format!(
        "SELECT * FROM {table} WHERE {key}=? ORDER BY {order}"
    ))?;
    let mut rows = stmt.query([id])?;
    let mut result = vec![];
    while let Some(row) = rows.next()? {
        let mut out = json!({});
        for (i, column) in row.as_ref().column_names().into_iter().enumerate() {
            if ignored.contains(&column) {
                continue;
            }
            let value = match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(n) => json!(n),
                ValueRef::Blob(_) => json!({"invalid":true}),
            };
            if fields.contains(&column) {
                out[column] = value;
                continue;
            }
            if value.is_null() {
                continue;
            }
            let dflt = defaults
                .get(column)
                .and_then(Option::as_deref)
                .map(|s| s.trim().trim_matches('\'').replace("''", "'"));
            if dflt.as_deref() == Some(value.as_str().unwrap_or(&value.to_string())) {
                continue;
            }
            let path = format!("{table}.{column}");
            problems.push(json!({"path":path,"code":"UNCLASSIFIED_SOURCE_FIELD","message":format!("{path} holds a value this version cannot capture; refusing to drop it silently."),"blocking":true}));
        }
        result.push(out);
    }
    Ok(result)
}
fn related(db: &Connection, id: &str, issues: &mut Vec<Value>) -> Result<Value> {
    let mut out = json!({});
    for (name, spec) in SPEC["related"].as_object().unwrap() {
        let cols = |field: &str| {
            spec[field]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
        };
        let fields = cols("config");
        let rows = read(
            db,
            id,
            spec["table"].as_str().unwrap(),
            spec["keyColumn"].as_str().unwrap(),
            &fields,
            &cols("ignored"),
            issues,
        )?;
        let mut items = vec![];
        for (i, raw) in rows.into_iter().enumerate() {
            if name == "groups" {
                items.push(raw["group_id"].clone());
                continue;
            }
            let mut item = json!({});
            for field in &fields {
                let v = &raw[*field];
                item[backup::camel(field)] = match *field {
                    "metric" if v != "input" && v != "output" => continue,
                    "enabled" => json!(flag(v, true)),
                    "excluded" => json!(flag(v, false)),
                    "request_tags" => {
                        match serde_json::from_str::<Vec<String>>(v.as_str().unwrap_or("[]")) {
                            Ok(tags) => json!(tags),
                            Err(_) => {
                                issues.push(json!({"path":format!("related.reasoningRules.{i}.requestTags"),"code":"UNREADABLE_SOURCE_FIELD","message":"The stored request tags of this reasoning rule cannot be read.","blocking":true}));
                                json!([])
                            }
                        }
                    }
                    "reset_time" if name == "domainBudget" && v.is_null() => json!("00:00"),
                    "reset_interval" if name == "domainBudget" && v.is_null() => json!("daily"),
                    "warning_threshold" if v.is_null() => json!(0.8),
                    "daily_limit_usd" | "weekly_limit_usd" | "monthly_limit_usd" if v.is_null() => {
                        json!(0)
                    }
                    _ => v.clone(),
                };
            }
            items.push(item);
        }
        out[if name == "groups" { "groupIds" } else { name }] =
            if matches!(name.as_str(), "domainBudget" | "quotaLimits") {
                items.pop().unwrap_or_default()
            } else {
                Value::Array(items)
            };
    }
    Ok(out)
}
pub(super) fn preview(db: &Connection, id: &str) -> Result<Value> {
    let specs = SPEC["fields"].as_array().unwrap();
    let mut fields = specs
        .iter()
        .map(|s| s["column"].as_str().unwrap())
        .collect::<Vec<_>>();
    fields.extend(["expires_at", "revoked_at", "created_at", "source"]);
    let mut issues = vec![];
    let raw = read(
        db,
        id,
        "api_keys",
        "id",
        &fields,
        &[
            "id",
            "name",
            "machine_id",
            "key",
            "key_hash",
            "key_prefix",
            "last_used_at",
        ],
        &mut issues,
    )?
    .pop()
    .ok_or_else(|| fail(404, "KEY_NOT_FOUND", "Key not found"))?;
    let mut key = json!({});
    for spec in specs {
        let field = spec["field"].as_str().unwrap();
        if let Some(v) = decode(spec, &raw) {
            key[field] = v;
        } else {
            issues.push(json!({"path":format!("key.{field}"),"code":"UNREADABLE_SOURCE_FIELD","message":format!("The stored value of {field} cannot be read; fix it on the key before saving a template."),"blocking":true}));
        }
    }
    if key["allowedModels"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        key["modelAccessMode"] = json!("restricted");
    }
    let mut warnings = vec![];
    let expiry = lifecycle(&raw, &mut key, &mut warnings);
    let related = related(db, id, &mut issues)?;
    excluded(
        db,
        id,
        &raw["source"],
        related["groupIds"] != json!([]),
        &mut warnings,
    )?;
    let policy = json!({"schemaVersion":1,"key":key,"related":related,"expiry":expiry});
    let error = if !issues.is_empty() {
        Some("The key holds settings that cannot be captured faithfully; fix them on the key first")
    } else if let Err(errors) = validate::parse("policy", &policy) {
        issues = errors;
        Some("The key holds settings outside the editable ranges; fix them on the key first")
    } else {
        None
    };
    if let Some(msg) = error {
        return Err(Failure(422,json!({"code":"SOURCE_POLICY_UNREADABLE","error":msg,"warnings":warnings,"issues":issues})).into());
    }
    Ok(
        json!({"referenceIssues":references::check(db,&policy)?,"policy":policy,"warnings":warnings}),
    )
}
