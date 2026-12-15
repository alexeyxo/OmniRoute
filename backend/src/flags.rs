// Mirrors src/shared/utils/featureFlags.ts. Overrides in this namespace are
// stored as plain strings, including "true" and "1", never JSON literals.
use super::*;
use axum::http::{HeaderMap, Method};
use rusqlite::{Connection, OptionalExtension};
use std::{collections::BTreeMap, sync::LazyLock};
const POLICY: &str = "UNPRICED_USAGE_BUDGET_POLICY";
const LEGACY: &str = "USAGE_LIMIT_IGNORE_UNPRICED";
const LANES: &str = "OMNIROUTE_CHAT_VIRTUAL_LANES";
const ALIASES: &str = "EXPOSE_CC_DISCOVERY_ALIASES";
static FLAGS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../schema/flags.json")).expect("flag definitions")
});
type Overrides = BTreeMap<String, String>;

pub(super) fn unpriced(db: &Connection) -> Result<String> {
    let overrides=db.prepare("SELECT key,value FROM key_value WHERE namespace='feature_flags' AND key IN ('UNPRICED_USAGE_BUDGET_POLICY','USAGE_LIMIT_IGNORE_UNPRICED')")?
        .query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<Overrides>>()?;
    let policy = resolve(
        &json!({"key":POLICY,"defaultValue":"fail_closed"}),
        &overrides,
        false,
    );
    Ok(policy["effectiveValue"].as_str().unwrap().to_owned())
}
pub fn require_key(db: &Connection) -> Result<bool> {
    if env::var("OMNIROUTE_CONTAINER").as_deref() == Ok("1") {
        return Ok(true);
    }
    disabled_by_default(db, "REQUIRE_API_KEY")
}
pub(crate) fn disabled_by_default(db: &Connection, flag: &str) -> Result<bool> {
    enabled(db, flag, false)
}
pub(crate) fn enabled(db: &Connection, flag: &str, default: bool) -> Result<bool> {
    let stored = db
        .query_row(
            "SELECT value FROM key_value WHERE namespace='feature_flags' AND key=?",
            [flag],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let value = stored.or_else(|| environment(flag));
    Ok(value.map_or(default, |v| active(&v.trim().to_ascii_lowercase())))
}
fn active(value: &str) -> bool {
    matches!(value, "true" | "1" | "yes")
}
fn environment(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}
fn value(overrides: &Overrides, key: &str, default: &str) -> (String, &'static str) {
    if let Some(v) = overrides.get(key) {
        (v.clone(), "db")
    } else if let Some(v) = environment(key) {
        (v, "env")
    } else {
        (default.into(), "default")
    }
}

fn resolve(def: &Value, db: &Overrides, display: bool) -> Value {
    let key = def["key"].as_str().unwrap();
    let (mut effective, mut source) =
        value(db, key, def["defaultValue"].as_str().unwrap_or("false"));
    let mut out = def.clone();
    if key == POLICY {
        out["configuredSource"] = json!(source);
        let legacy = source == "default";
        out["sourceKey"] = json!(if legacy { LEGACY } else { POLICY });
        let free = if legacy {
            let (flag, origin) = value(db, LEGACY, "false");
            source = origin;
            active(&flag)
        } else {
            effective == "count_as_zero"
        };
        effective = if free { "count_as_zero" } else { "fail_closed" }.into();
    } else if display && matches!(key, LANES | ALIASES) {
        let env = environment(key);
        let forced = env.as_deref().is_some_and(|v| matches!(v, "true" | "1"));
        let enabled = if forced || (key == LANES && env.is_some()) {
            source = "env";
            forced
        } else if let Some(v) = db.get(key) {
            source = "db";
            matches!(v.as_str(), "true" | "1") || (key == LANES && v == "yes")
        } else {
            source = "default";
            false
        };
        effective = enabled.to_string();
    }
    out["source"] = json!(source);
    out["effectiveValue"] = json!(effective);
    out
}

fn list(overrides: &Overrides) -> Value {
    let flags = FLAGS
        .iter()
        .map(|def| resolve(def, overrides, true))
        .collect::<Vec<_>>();
    let n = flags.len();
    let on = flags
        .iter()
        .filter(|f| f["effectiveValue"].as_str().is_some_and(active))
        .count();
    let count = |source: &str| {
        flags
            .iter()
            .filter(|f| f.get("configuredSource").unwrap_or(&f["source"]) == source)
            .count()
    };
    json!({"flags":flags,"summary":{"total":n,"active":on,"inactive":n-on,"overriddenByDb":count("db"),"overriddenByEnv":count("env")}})
}
fn failure(message: impl AsRef<str>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":message.as_ref()})),
    )
        .into_response()
}
fn update(db: &Connection, mut overrides: Overrides, body: &[u8]) -> Result<Response> {
    let Ok(raw) = serde_json::from_slice::<Value>(body) else {
        return Ok(failure("Invalid JSON body"));
    };
    if !raw.is_object() {
        let kind = match raw {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            _ => "number",
        };
        return Ok(validation::invalid(vec![
            json!({"field":"","message":format!("Invalid input: expected object, received {kind}")}),
        ]));
    }
    let mut issues = vec![];
    if raw["key"].as_str().is_none_or(str::is_empty) {
        issues.extend(validation::string_issues(&raw, &["key"]));
    }
    if raw.get("value").is_some_and(|v| !v.is_string()) {
        issues.extend(validation::string_issues(&raw, &["value"]));
    }
    if !issues.is_empty() {
        return Ok(validation::invalid(issues));
    }
    let key = raw["key"].as_str().unwrap();
    let Some(def) = FLAGS.iter().find(|def| def["key"] == key) else {
        return Ok(failure(format!("Unknown feature flag key: {key}")));
    };
    let prev = resolve(def, &overrides, false);
    if let Some(v) = raw["value"].as_str() {
        if let Some(allowed) = def["enumValues"].as_array()
            && def["type"] == "enum"
            && !allowed.contains(&raw["value"])
        {
            let values = allowed
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            return Ok(failure(format!(
                "Invalid value \"{v}\" for enum flag {key}. Allowed: {values}"
            )));
        }
        db.execute(
            "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('feature_flags',?,?)",
            [key, v],
        )?;
        overrides.insert(key.to_owned(), v.to_owned());
    } else {
        db.execute(
            "DELETE FROM key_value WHERE namespace='feature_flags' AND key=?",
            [key],
        )?;
        overrides.remove(key);
    }
    let after = resolve(def, &overrides, key == LANES);
    let mut result = json!({"key":key,"effectiveValue":after["effectiveValue"],"source":after["source"],
        "previousValue":prev["effectiveValue"],"previousSource":prev["source"],"requiresRestart":def["requiresRestart"]});
    if key == POLICY {
        for (field, before) in [
            ("sourceKey", "previousSourceKey"),
            ("configuredSource", "previousConfiguredSource"),
        ] {
            result[field] = after[field].clone();
            result[before] = prev[field].clone();
        }
    }
    Ok(Json(result).into_response())
}
pub async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    body: axum::body::Bytes,
) -> Response {
    // Require a signed dashboard session even when the dashboard is public.
    if !auth::valid(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Unauthorized"})),
        )
            .into_response();
    }
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        let response=if method==Method::DELETE{
            let count=tx.execute("DELETE FROM key_value WHERE namespace='feature_flags'",[])?;
            let plural=if count==1{""}else{"s"};
            Json(json!({"cleared":count,"message":format!("Cleared {count} feature flag override{plural}")})).into_response()
        }else{
            let overrides=tx.prepare("SELECT key,value FROM key_value WHERE namespace='feature_flags'")?
                .query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<Overrides>>()?;
            if method==Method::PUT{update(&tx,overrides,&body)?}else{Json(list(&overrides)).into_response()}
        };
        tx.commit()?;
        Ok(response)
    }).await.unwrap_or_else(internal)
}
