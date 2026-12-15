use super::*;
use std::collections::HashSet;

pub(super) fn sensitive(k: &str) -> bool {
    let name = k.to_ascii_lowercase().replace(['-', '_'], "");
    [
        "auth",
        "cookie",
        "apikey",
        "token",
        "secret",
        "password",
        "credential",
        "runtimekey",
        "storagestate",
        "capability",
        "omnirouteleaseowner",
        "selfloopkeyid",
        "playgroundkeyid",
        "privatekey",
    ]
    .iter()
    .any(|s| name.contains(s))
        && !matches!(
            name.as_str(),
            "maxtokens"
                | "maxcompletiontokens"
                | "maxoutputtokens"
                | "prompttokens"
                | "completiontokens"
                | "totaltokens"
        )
}
pub(super) fn scrub(s: &str) -> String {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:bearer\s+|basic\s+|sk-|ghp_|AIza|eyJ[a-z0-9_-]+\.)[a-z0-9._~+/=-]+|(?:password|api[-_]?key|access[-_]?token|secret)\s*[:=]\s*[^\s,;]+|[\w.+-]+@[\w.-]+\.[a-z]{2,}").unwrap()
    });
    PATTERN.replace_all(s, "[REDACTED]").into_owned()
}
fn clean(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, item) in map {
                if sensitive(k) {
                    *item = json!("[REDACTED]")
                } else {
                    clean(item)
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(clean),
        Value::String(s) => *s = scrub(s),
        _ => (),
    }
}
fn body(v: &Value, cap: usize, truncated: &mut bool) -> Value {
    let Some(text) = v.as_str() else {
        return Value::Null;
    };
    let mut s = if let Ok(mut data) = serde_json::from_str::<Value>(text) {
        clean(&mut data);
        data.to_string()
    } else {
        scrub(text)
    };
    if s.len() > cap {
        s.truncate(s.floor_char_boundary(cap));
        s.push_str("…[truncated]");
        *truncated = true;
    }
    json!(s)
}

// The two transports encode evidence as a JSON string. Preserve field order
// and discard everything outside the published metering contract.
fn usage_evidence(value: &Value) -> Option<(String, bool)> {
    let raw: Value = serde_json::from_str(value.as_str()?).ok()?;
    let data = raw
        .get("usage_evidence")
        .or_else(|| raw.get("usageEvidence"))
        .unwrap_or(&raw);
    let mut fields = vec![];
    let mut estimated = false;
    for key in ["input", "output", "cacheRead", "cacheCreation"] {
        let source = data[key]["source"].as_str()?;
        if !matches!(source, "estimated" | "reported" | "unknown") {
            return None;
        }
        estimated |= source == "estimated";
        let method = data[key]["method"]
            .as_str()
            .map(|m| format!(r#","method":{}"#, json!(m)))
            .unwrap_or_default();
        fields.push(format!(r#""{key}":{{"source":"{source}"{method}}}"#));
    }
    Some((format!("{{{}}}", fields.join(",")), estimated))
}

fn projection(name: &str, fields: &HashSet<String>, bodies: bool) -> String {
    match name{
    "account"=>"COALESCE(NULLIF(pc.name,''),NULLIF(pc.email,''),cl.account)".into(),
    "provider_display"=>"COALESCE(NULLIF(trim(pn.name),''),NULLIF(trim(pn.prefix),''))".into(),
    "requested_model"=>"CASE WHEN pn.prefix!='' AND substr(cl.requested_model,1,length(cl.provider)+1)=cl.provider||'/'
        THEN pn.prefix||substr(cl.requested_model,length(cl.provider)+1) ELSE cl.requested_model END".into(),
    "duration_ms"=>"cl.duration".into(),
    "tokens_cache_write"=>"cl.tokens_cache_creation".into(),
    "error_summary" if !fields.contains(name)=>"cl.error".into(),
    "request_body"|"response_body" if !bodies=>"NULL".into(),
    "has_request_body" if !fields.contains(name)=>"length(cl.request_body)>0".into(),
    "has_response_body" if !fields.contains(name)=>"length(cl.response_body)>0".into(),
    "usage_estimated" if fields.contains("usage_provenance")=>"cl.usage_provenance='estimated'".into(),
    _ if name.starts_with("pipeline_")=>"NULL".into(),
    _ if fields.contains(name)=>format!("cl.{name}"),
    _=>"NULL".into()
 }
}

fn attach_details(db: &Connection, row: &mut Value, cap: usize, clipped: &mut bool) -> Result<()> {
    const SQL: &str = "SELECT client_request,translated_request,provider_response,client_response
    FROM request_detail_logs WHERE call_log_id=? ORDER BY timestamp DESC LIMIT 1";
    if row["has_pipeline_details"] == true
        && let Some(detail) = native::rows(db, SQL, [row["id"].as_str()])?.pop()
    {
        for (dst, src) in [
            ("pipeline_client_request", "clientRequest"),
            ("pipeline_provider_request", "translatedRequest"),
            ("pipeline_provider_response", "providerResponse"),
            ("pipeline_client_response", "clientResponse"),
        ] {
            row[dst] = body(&detail[src], cap, clipped);
        }
    }
    for k in ["request_body", "response_body"] {
        row[k] = body(&row[k], cap, clipped)
    }
    Ok(())
}

// Project only the export contract. Optional columns exist in newer SQLite snapshots.
pub(super) fn batch(
    db: &Connection,
    cursor: i64,
    through: i64,
    limit: i64,
    bodies: bool,
    cap: usize,
) -> Result<Vec<Value>> {
    let fields = db
        .prepare("PRAGMA table_info(call_logs)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let mut cols = vec!["cl.rowid AS rowId".to_owned()];
    for column in SPEC["bigQueryTable"]["fields"].as_array().unwrap() {
        let name = column["name"].as_str().unwrap();
        let source = projection(name, &fields, bodies);
        cols.push(format!("{source} AS {name}"));
    }
    let sql = format!(
        "SELECT {} FROM call_logs cl LEFT JOIN provider_connections pc ON pc.id=cl.connection_id LEFT JOIN provider_nodes pn ON pn.id=cl.provider WHERE cl.rowid>? AND cl.rowid<=? ORDER BY cl.rowid LIMIT ?",
        cols.join(",")
    );
    let mut stmt = db.prepare(&sql)?;
    let mut batch = vec![];
    let mut size = 0;
    for item in stmt.query_map(params![cursor, through, limit], |r| {
        admin::row_value(r, true)
    })? {
        let mut row = item?;
        if row["detail_state"] == "pending" && bodies {
            break;
        }
        for k in [
            "has_pipeline_details",
            "has_request_body",
            "has_response_body",
            "model_pinned",
            "usage_estimated",
        ] {
            row[k] = json!(row[k] == 1)
        }
        if row["cache_source"].as_str().is_none_or(str::is_empty) {
            row["cache_source"] = json!("upstream")
        }
        if let Some(message) = row["error_summary"].as_str() {
            row["error_summary"] = json!(scrub(message))
        }
        if let Some((text, estimated)) = usage_evidence(&row["usage_evidence"]) {
            row["usage_evidence"] = json!(text);
            if estimated {
                row["usage_estimated"] = json!(true);
            }
        } else {
            row["usage_evidence"] = Value::Null;
        }
        let mut clipped = false;
        if bodies {
            attach_details(db, &mut row, cap, &mut clipped)?;
        }
        row["bodies_truncated"] = json!(clipped);
        size += row.to_string().len();
        batch.push(row);
        if size >= 16 * 1024 * 1024 {
            break;
        }
    }
    Ok(batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn body_limits_and_metering() {
        let mut clipped = false;
        assert_eq!(body(&json!("你好"), 4, &mut clipped), "你…[truncated]");
        assert!(clipped);
        let field = json!({"source":"unknown"});
        let value = json!({"input":{"source":"estimated","method":"fixture","extra":"private"},"output":field,"cacheRead":field,"cacheCreation":field});
        let (data, estimated) = usage_evidence(&json!(value.to_string())).unwrap();
        assert!(estimated);
        assert!(!data.contains("private"));
        assert!(usage_evidence(&json!("{}")).is_none());
        assert!(serde_json::from_str::<Value>(&data).is_ok());
    }
}
