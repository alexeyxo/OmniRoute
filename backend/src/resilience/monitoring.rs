// Shared, credential-free inputs for the operator health views.
use super::*;
use crate::catalog::overrides::provider as canonical;
use chrono::{DateTime, SecondsFormat, Utc};

fn text(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}
fn millis(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    let s = text(v)?;
    s.parse().ok().or_else(|| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.timestamp_millis())
    })
}
fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn label(row: &Value) -> String {
    let value = ["name", "displayName", "email", "id"]
        .iter()
        .find_map(|key| text(&row[*key]))
        .unwrap_or("connection");
    let masked = if let Some((name, domain)) = value.rsplit_once('@')
        && name.chars().count() > 1
        && !domain.is_empty()
    {
        format!("{}***@{domain}", name.chars().next().unwrap())
    } else {
        value.to_owned()
    };
    if masked.encode_utf16().count() > 80 {
        let units = masked.encode_utf16().take(77).collect::<Vec<_>>();
        return format!("{}…", String::from_utf16_lossy(&units));
    }
    masked
}
fn terminal(row: &Value) -> bool {
    ["testStatus", "lastErrorType"]
        .iter()
        .filter_map(|k| text(&row[*k]))
        .any(|v| {
            matches!(
                v.to_ascii_lowercase().as_str(),
                "banned" | "expired" | "credits_exhausted"
            )
        })
}
fn active(row: &Value) -> bool {
    row["isActive"] != 0 && row["isActive"] != false
}
fn remaining(row: &Value, now: i64) -> i64 {
    millis(&row["rateLimitedUntil"])
        .unwrap_or(0)
        .saturating_sub(now)
        .max(0)
}
#[derive(Default)]
struct Provider {
    order: usize,
    connections: Vec<Value>,
    locks: Vec<Value>,
    breaker: Value,
}
type Providers = BTreeMap<String, Provider>;
fn sources(
    db: &Connection,
    locks: &Value,
    filter: Option<&str>,
    now: i64,
    autopilot: bool,
) -> Result<Providers> {
    let mut providers = Providers::new();
    let accept = |p: &str| filter.is_none_or(|id| id == p);
    if let Some(id) = filter {
        providers.entry(id.into()).or_default();
    }
    let mut owners = BTreeMap::new();
    for row in rows(db,"SELECT id,provider,name,display_name,email,default_model,is_active,test_status,
        error_code,last_error_type,last_error_at,last_error,backoff_level,rate_limited_until,updated_at
        FROM provider_connections ORDER BY priority,updated_at DESC",[])?{
        let Some(p)=text(&row["provider"]).map(canonical) else{continue;};
        if let Some(id)=text(&row["id"]){owners.insert(id.to_owned(),p.to_owned());}
        if accept(p){
            let order=providers.len();
            let item=providers.entry(p.into()).or_default();
            if item.connections.is_empty(){item.order=order;}
            item.connections.push(row);
        }
    }
    for l in locks["items"].as_array().into_iter().flatten() {
        if let Some(p) = text(&l["provider"]).map(canonical)
            && accept(p)
        {
            providers.entry(p.into()).or_default().locks.push(l.clone());
        }
    }
    let times = db
        .prepare("SELECT name,last_failure_time FROM domain_circuit_breakers")?
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    for mut b in connections::breaker_data(db, now, now)? {
        let Some(name) = text(&b["name"]) else {
            continue;
        };
        if autopilot && (name.starts_with("test-") || name.starts_with("test_")) {
            continue;
        }
        let p = owners
            .get(name)
            .map(String::as_str)
            .unwrap_or_else(|| canonical(name))
            .to_owned();
        if !accept(&p) {
            continue;
        }
        let t = times.get(name).copied().flatten();
        b["lastFailureTime"] = json!(t);
        let current = &mut providers.entry(p).or_default().breaker;
        let priority = |x: &Value| match x["state"].as_str() {
            Some("OPEN") => 3,
            Some("HALF_OPEN") => 2,
            Some(_) => 1,
            None => 0,
        };
        if priority(&b) > priority(current) {
            *current = b;
        }
    }
    Ok(providers)
}

pub(super) mod autopilot;
pub(super) mod matrix;
pub(super) mod models;
pub(super) use matrix::handle;
