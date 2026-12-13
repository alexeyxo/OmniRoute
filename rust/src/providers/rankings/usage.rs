use super::*;
use chrono::{DateTime, Duration, SecondsFormat, Utc};

fn family(id: &str) -> &str {
    CATALOG["families"][id].as_str().unwrap_or(id)
}

fn totals(db: &Connection, hours: i64, now: DateTime<Utc>) -> Result<BTreeMap<String, Value>> {
    let cutoff = (now - Duration::hours(hours)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut by_family = BTreeMap::new();
    for mut r in native::rows(
        db,
        include_str!("usage.sql"),
        params![
            cutoff,
            CATALOG["noauth"].to_string(),
            CATALOG["families"].to_string()
        ],
    )? {
        let provider = r.as_object_mut().unwrap().remove("provider").unwrap();
        r.as_object_mut()
            .unwrap()
            .entry("avgLatencyMs")
            .or_insert(Value::Null);
        let n = r["requests"].as_f64().unwrap_or_default();
        r["successRate"] =
            json!((n >= 5.0).then(|| r["successes"].as_f64().unwrap_or_default() / n));
        r["windowHours"] = json!(hours);
        by_family.insert(provider.as_str().unwrap().to_owned(), r);
    }
    Ok(by_family)
}

pub(super) fn attach(
    db: &Connection,
    rows: &mut Vec<Value>,
    configured: bool,
    available: bool,
    hours: Option<i64>,
) -> Result<()> {
    let now = Utc::now();
    let mut connections = BTreeMap::<String, Vec<Value>>::new();
    let sql = "SELECT provider,test_status,rate_limited_until FROM provider_connections
        WHERE is_active=1 AND provider IS NOT NULL ORDER BY priority,updated_at DESC";
    for mut connection in native::rows(db, sql, [])? {
        let id = connection["provider"].take();
        let mut connection = json!({"rateLimitedUntil":connection["rateLimitedUntil"],"testStatus":connection["testStatus"]});
        let status = connection["testStatus"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let until = connection["rateLimitedUntil"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok());
        connection["state"] = json!(if matches!(
            status.as_str(),
            "credits_exhausted" | "banned" | "expired"
        ) {
            "down"
        } else if until.is_some_and(|t| t > now) {
            "degraded"
        } else {
            "healthy"
        });
        if let Some(p) = id.as_str() {
            connections
                .entry(p.to_owned())
                .or_default()
                .push(connection);
        }
    }
    let usage = hours
        .map(|h| totals(db, h, now))
        .transpose()?
        .unwrap_or_default();
    rows.retain_mut(|row| {
        let id = row["id"].as_str().unwrap();
        let Some(conns) = connections.get(id) else {
            return !(configured || available);
        };
        if available && !conns.iter().any(|c| c["state"] == "healthy") {
            return false;
        }
        let state = if conns.iter().all(|c| c["state"] == "down") {
            "down"
        } else if conns.iter().any(|c| c["state"] != "healthy") {
            "degraded"
        } else {
            "healthy"
        };
        let mut reliability = json!({"connections":conns,"state":state});
        if let Some(totals) = usage.get(family(id)) {
            reliability["usage"] = totals.clone();
        }
        row["reliability"] = reliability;
        true
    });
    Ok(())
}
