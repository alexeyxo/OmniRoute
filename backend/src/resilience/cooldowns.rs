use super::*;
use axum::body::Bytes;

pub(super) fn bad(message: &str) -> Response {
    (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":message,"type":"invalid_request_error","code":"bad_request"}}))).into_response()
}
pub(super) fn received(value: &Value) -> &'static str {
    match value {
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Bool(_) => "boolean",
        Value::Null => "null",
    }
}
fn text_issue(v: &Value) -> Option<String> {
    let Some(s) = v.as_str() else {
        return Some(format!(
            "Invalid input: expected string, received {}",
            received(v)
        ));
    };
    match s.trim().encode_utf16().count() {
        0 => Some("Too small: expected string to have >=1 characters".into()),
        1..=128 => None,
        _ => Some("Too big: expected string to have <=128 characters".into()),
    }
}
fn validate(body: &Value) -> Vec<Value> {
    let Some(o) = body.as_object() else {
        return vec![
            json!({"field":"","message":format!("Invalid input: expected object, received {}",received(body))}),
        ];
    };
    let mut errors = vec![];
    let mut fatal = false;
    if let Some(v) = o.get("connectionIds") {
        if let Some(ids) = v.as_array() {
            for (i, id) in ids.iter().enumerate() {
                if let Some(msg) = text_issue(id) {
                    fatal |= !id.is_string();
                    errors.push(json!({"field":format!("connectionIds.{i}"),"message":msg}));
                }
            }
            if ids.len() > 1000 {
                errors.push(json!({"field":"connectionIds","message":"Too big: expected array to have <=1000 items"}));
            }
        } else {
            fatal = true;
            errors.push(json!({"field":"connectionIds","message":format!("Invalid input: expected array, received {}",received(v))}));
        }
    }
    if let Some(v) = o.get("all")
        && !v.is_boolean()
    {
        fatal = true;
        errors.push(json!({"field":"all","message":format!("Invalid input: expected boolean, received {}",received(v))}));
    }
    if let Some(v) = o.get("provider")
        && let Some(message) = text_issue(v)
    {
        fatal |= !v.is_string();
        errors.push(json!({"field":"provider","message":message}));
    }
    let extra: Vec<_> = o
        .keys()
        .filter(|k| !matches!(k.as_str(), "all" | "provider" | "connectionIds"))
        .collect();
    if !extra.is_empty() {
        fatal = true;
        let label = if extra.len() == 1 { "key" } else { "keys" };
        let fields = extra
            .iter()
            .map(|k| format!("{k:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        errors.push(
            json!({"field":"","message":format!("Unrecognized {label}: {fields}"),"keys":extra}),
        );
    }
    if !fatal && body["all"] != true && body["connectionIds"].as_array().is_none_or(Vec::is_empty) {
        errors.push(json!({"field":"","message":"Provide connectionIds or set all to true"}));
    }
    errors
}

fn records(db: &Connection, provider: Option<&str>) -> Result<Vec<Value>> {
    rows(
        db,
        "SELECT id,provider,NULLIF(name,'') AS name,coalesce(auth_type,'') auth_type,
        coalesce(priority,0) priority,is_active,lower(trim(nullif(test_status,''))) test_status,
        nullif(error_code,'') error_code, nullif(last_error_type,'') last_error_type,
        nullif(last_error_at,'') last_error_at, nullif(rate_limited_until,'') rate_limited_until,
        coalesce(backoff_level,0) backoff_level, coalesce(last_error,'')<>'' has_error
        FROM provider_connections WHERE (?1 IS NULL OR provider=?1)
        ORDER BY priority ASC, updated_at DESC LIMIT 1000",
        [provider],
    )
}
fn terminal(row: &Value) -> bool {
    matches!(
        row["testStatus"].as_str(),
        Some("banned" | "expired" | "credits_exhausted")
    )
}
pub(super) fn epoch(s: &str) -> Option<i64> {
    let s = s.trim();
    s.parse::<i64>()
        .ok()
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|d| d.timestamp_millis())
        })
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%F %T%.f")
                .ok()
                .map(|d| d.and_utc().timestamp_millis())
        })
}
fn remaining(row: &Value, now: i64) -> i64 {
    row["rateLimitedUntil"]
        .as_str()
        .and_then(epoch)
        .unwrap_or(0)
        .saturating_sub(now)
        .max(0)
}
fn list(db: &Connection, provider: Option<&str>) -> Result<Value> {
    let mut connections = records(db, provider)?;
    let now = chrono::Utc::now();
    for row in &mut connections {
        let ms = remaining(row, now.timestamp_millis());
        row.as_object_mut().unwrap().remove("hasError");
        for field in [
            "name",
            "testStatus",
            "lastErrorAt",
            "lastErrorType",
            "rateLimitedUntil",
            "errorCode",
        ] {
            row.as_object_mut()
                .unwrap()
                .entry(field)
                .or_insert(Value::Null);
        }
        row["isActive"] = json!(row["isActive"] == true || row["isActive"] == 1);
        row["status"] = json!(if terminal(row) {
            "terminal"
        } else if ms > 0 {
            "cooling_down"
        } else if row["testStatus"] == "unavailable" {
            "unavailable"
        } else {
            "healthy"
        });
        row["cooldownRemainingMs"] = json!(ms);
        // This server currently enforces rate limits at connection granularity.
        row["lockouts"] = json!([]);
    }
    Ok(
        json!({"connections":connections,"generatedAt":now.to_rfc3339_opts(chrono::SecondsFormat::Millis,true)}),
    )
}
pub(crate) fn clear(db: &Connection, body: Value) -> Result<Value> {
    let ids: BTreeSet<_> = body["connectionIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::trim))
        .collect();
    let tx = db.unchecked_transaction()?;
    let mut cleared = 0;
    let mut unchanged = 0;
    let mut skipped = 0;
    for row in records(&tx, body["provider"].as_str().map(str::trim))? {
        let id = row["id"].as_str().unwrap_or_default();
        if body["all"] != true && !ids.contains(id) {
            continue;
        }
        if terminal(&row) {
            skipped += 1;
            continue;
        }
        if row["hasError"] != 1
            && row["hasError"] != true
            && row["rateLimitedUntil"].is_null()
            && row["lastErrorType"].is_null()
            && row["errorCode"].is_null()
            && row["testStatus"].as_str().is_none_or(|s| s == "active")
        {
            unchanged += 1;
            continue;
        }
        cleared+=tx.execute("UPDATE provider_connections SET test_status='active', last_error=NULL,
            last_error_at=NULL,last_error_type=NULL,last_error_source=NULL,error_code=NULL,
            rate_limited_until=NULL,backoff_level=0,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",[id])?;
    }
    tx.commit()?;
    Ok(
        json!({"ok":true,"cleared":cleared,"unchanged":unchanged,"skippedTerminal":skipped,"lockoutsCleared":0}),
    )
}
pub(super) async fn handler(
    State(app): State<App>,
    method: Method,
    Query(query): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Response {
    let data = if method == Method::POST {
        let Ok(input) = serde_json::from_slice::<Value>(&body) else {
            return bad("Invalid JSON body");
        };
        let issues = validate(&input);
        if !issues.is_empty() {
            return validation::invalid(issues);
        }
        app.store.run(move |db| clear(db, input)).await
    } else {
        let provider = query.get("provider").filter(|s| !s.is_empty()).cloned();
        if provider
            .as_ref()
            .is_some_and(|s| text_issue(&json!(s)).is_some())
        {
            return bad("Invalid provider");
        }
        app.store
            .run(move |db| list(db, provider.as_deref().map(str::trim)))
            .await
    };
    data.map(|v| Json(v).into_response())
        .unwrap_or_else(internal)
}
