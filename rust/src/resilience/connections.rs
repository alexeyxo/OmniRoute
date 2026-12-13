use super::*;
use chrono::{DateTime, SecondsFormat, Utc};

fn category(code: &str) -> &'static str {
    let code = code.to_lowercase();
    let matches = |words: &[&str]| words.iter().any(|w| code.contains(w));
    if matches(&["rate", "429", "quota"]) {
        "rate_limit"
    } else if matches(&["auth", "401", "403", "key"]) {
        "auth"
    } else if matches(&["500", "502", "503", "504"]) {
        "server"
    } else if matches(&["404", "not_found", "model"]) {
        "not_found"
    } else {
        "other"
    }
}
fn availability(row: &Value, status: &str, until: Option<i64>, now: i64) -> Value {
    if row["isActive"] == false {
        return json!({"state":"DISABLED"});
    }
    if matches!(status, "expired" | "credits_exhausted" | "banned") {
        let fresh = row["lastErrorAt"]
            .as_str()
            .and_then(cooldowns::epoch)
            .is_some_and(|t| now.saturating_sub(t) <= 86400000);
        if !fresh {
            return json!({"state":"STALE_TERMINAL","previousState":status});
        }
        if status == "expired" {
            return json!({"state":"AUTH_EXPIRED","action":"REAUTHENTICATE"});
        }
        if status == "banned" {
            return json!({"state":"DISABLED"});
        }
        let mut state = json!({"state":"QUOTA_EXHAUSTED"});
        if let Some(t) = until.and_then(DateTime::from_timestamp_millis) {
            state["nextEligibleRecheckAt"] = json!(t.to_rfc3339_opts(SecondsFormat::Millis, true));
        }
        return state;
    }
    if until.is_some_and(|v| v > now)
        || row["lastErrorType"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    {
        return json!({"state":"UNHEALTHY","retryable":true});
    }
    json!({"state":"AVAILABLE"})
}

fn query(q: BTreeMap<String, String>) -> std::result::Result<(i64, Option<String>), &'static str> {
    let raw = q
        .get("windowMs")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .unwrap_or("3600000");
    let n = raw.parse::<f64>().unwrap_or(f64::NAN);
    if n.is_nan() {
        return Err("Invalid input: expected number, received NaN");
    }
    if !n.is_finite() {
        return Err("Invalid input: expected number, received number");
    }
    if n.fract() != 0. {
        return Err("Invalid input: expected int, received number");
    }
    if n < 0. {
        return Err("Too small: expected number to be >=0");
    }
    if n > 86400000. {
        return Err("Too big: expected number to be <=86400000");
    }
    let provider = q.get("provider").map(|s| s.trim().to_string());
    if let Some(p) = &provider {
        if p.is_empty() {
            return Err("Too small: expected string to have >=1 characters");
        }
        if p.encode_utf16().count() > 64 {
            return Err("Too big: expected string to have <=64 characters");
        }
    }
    Ok((n as i64, provider))
}

pub(super) fn breaker_data(db: &Connection, now: i64, since: i64) -> Result<Vec<Value>> {
    let mut out = vec![];
    // The reference keeps a 20-entry transition history per breaker for this process.
    db.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS breaker_events (
        id INTEGER PRIMARY KEY, name TEXT NOT NULL, at INTEGER NOT NULL, event TEXT NOT NULL
    ); CREATE INDEX IF NOT EXISTS temp.breaker_history ON breaker_events(name,at);
    DELETE FROM temp.breaker_events WHERE name NOT IN (SELECT name FROM domain_circuit_breakers);",
    )?;
    let settings = dashboard::values(db, "settings")?;
    let stored = rows(db,"SELECT b.name,b.state,b.failure_count,b.last_failure_time,b.options,
            c.auth_type FROM domain_circuit_breakers b LEFT JOIN provider_connections c ON c.id=b.name",[])?;
    for row in stored {
        let options = row["options"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or_default();
        let mut state = row["state"]
            .as_str()
            .filter(|s| matches!(*s, "OPEN" | "HALF_OPEN" | "DEGRADED"))
            .unwrap_or("CLOSED");
        let mut count = row["failureCount"].as_u64().unwrap_or_default();
        let mut kind = options["lastFailureKind"]
            .as_str()
            .filter(|k| matches!(*k, "transient" | "rate_limit" | "quota_exhausted"));
        let last = row["lastFailureTime"].as_i64().unwrap_or_default();
        let timeout = match row["authType"].as_str() {
            Some(auth) => reset_ms(profile(&settings, auth)) as i64,
            None => 30000,
        };
        let cycles = options["openCycleCount"]
            .as_u64()
            .unwrap_or_default()
            .saturating_sub(3)
            .min(4);
        let age = now.saturating_sub(last);
        let remaining = (timeout << cycles).saturating_sub(age).max(0);
        let name = row["name"].as_str().unwrap_or_default();
        let transition = match state {
            "OPEN" if remaining == 0 => Some(("HALF_OPEN", "timeout-elapsed")),
            "DEGRADED" if age >= timeout * 16 => Some(("CLOSED", "failure-decay")),
            _ => None,
        };
        if let Some((to, reason)) = transition {
            let event =
                json!({"from":state,"to":to,"timestamp":now,"failureCount":count,"reason":reason});
            db.execute(
                "INSERT INTO temp.breaker_events(name,at,event) VALUES(?,?,?)",
                params![name, now, event.to_string()],
            )?;
            db.execute("DELETE FROM temp.breaker_events WHERE name=?1 AND id NOT IN (SELECT id FROM temp.breaker_events WHERE name=?1 ORDER BY id DESC LIMIT 20)",[name])?;
            if to == "CLOSED" {
                count = 0;
                kind = None;
            }
            state = to;
            db.execute("UPDATE domain_circuit_breakers SET state=?1,failure_count=?2,options=CASE WHEN ?1='CLOSED' AND json_valid(options) THEN json_set(options,'$.lastFailureKind',NULL,'$.kindFailureCounts',json('{}')) ELSE options END WHERE name=?3",params![state,count,row["name"].as_str()])?;
        }
        let history_sql =
            "SELECT event FROM temp.breaker_events WHERE name=? AND at BETWEEN ? AND ? ORDER BY id";
        let history = db
            .prepare_cached(history_sql)?
            .query_map(params![name, since, now], |r| r.get::<_, String>(0))?
            .map(|v| Ok(serde_json::from_str::<Value>(&v?)?))
            .collect::<Result<Vec<_>>>()?;
        let retry = if matches!(state, "OPEN" | "HALF_OPEN") {
            remaining
        } else {
            0
        };
        out.push(json!({"name":row["name"],"state":state,"failureCount":count,"retryAfterMs":retry,"lastFailureKind":kind,"transitionHistory":history}));
    }
    Ok(out)
}

fn overview(db: &Connection, provider: Option<String>, window: i64, locks: Value) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let mut degraded = Vec::new();
    // Only retrieve the public fields needed to describe availability.
    let rows = rows(
        &tx,
        "SELECT id,provider,name,auth_type,priority,is_active,test_status,error_code,
        last_error_type,last_error_at,backoff_level,rate_limited_until,last_used_at
        FROM provider_connections WHERE (?1 IS NULL OR provider=?1)
        ORDER BY priority ASC,updated_at DESC LIMIT 1000",
        [&provider],
    )
    .unwrap_or_else(|_| {
        degraded.push("database");
        vec![]
    });
    let total = tx
        .query_row(
            "SELECT count(*) FROM provider_connections WHERE (?1 IS NULL OR provider=?1)",
            [provider],
            |r| r.get::<_, usize>(0),
        )
        .unwrap_or_else(|_| {
            degraded.push("count");
            rows.len()
        });
    let now = Utc::now().timestamp_millis();
    let since = if window == 0 { 0 } else { now - window };
    let breakers = breaker_data(&tx, now, since).unwrap_or_else(|_| {
        degraded.push("circuitBreaker");
        vec![]
    });
    tx.commit()?;
    let mut by_name = BTreeMap::new();
    for b in &breakers {
        if let Some(name) = b["name"].as_str() {
            by_name.insert(catalog::provider_id(name),json!({"state":b["state"],"failureCount":b["failureCount"],"retryAfterMs":b["retryAfterMs"],"lastFailureKind":b["lastFailureKind"],"lastClose":null}));
        }
    }
    let mut per_connection = BTreeMap::<&str, Vec<Value>>::new();
    for item in locks["items"].as_array().into_iter().flatten() {
        if let Some(id) = item["connectionId"].as_str() {
            per_connection.entry(id).or_default().push(json!({"model":item["model"],"reason":item["reason"],"remainingMs":item["remainingMs"]}));
        }
    }
    let mut cooling = 0;
    let mut unhealthy = 0;
    let mut connections = vec![];
    for mut row in rows {
        let id = row["id"].as_str().unwrap_or_default();
        let provider = row["provider"].as_str().unwrap_or_default();
        let locked = per_connection.remove(id).unwrap_or_default();
        let breaker = by_name
            .get(id)
            .or_else(|| by_name.get(catalog::provider_id(provider)))
            .unwrap_or(&Value::Null);
        let status = row["testStatus"]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(|s| s.trim().to_lowercase());
        let until = row["rateLimitedUntil"].as_str().and_then(cooldowns::epoch);
        let ms = until.unwrap_or_default().saturating_sub(now).max(0);
        let test = status.as_deref().unwrap_or_default();
        let connection_status = if matches!(test, "banned" | "expired") {
            "terminal"
        } else if breaker["state"] == "OPEN" {
            "circuit_open"
        } else if ms > 0 {
            "cooling_down"
        } else {
            "healthy"
        };
        if ms > 0 {
            cooling += 1;
        }
        if matches!(
            breaker["state"].as_str(),
            Some("OPEN" | "HALF_OPEN" | "DEGRADED")
        ) {
            unhealthy += 1;
        }
        for key in [
            "name",
            "lastErrorType",
            "lastErrorAt",
            "lastUsedAt",
            "rateLimitedUntil",
        ] {
            if row[key].as_str().is_none_or(str::is_empty) {
                row[key] = Value::Null;
            }
        }
        row["isActive"] = json!(row["isActive"] == true);
        row["availability"] = availability(&row, test, until, now);
        row["connectionStatus"] = json!(connection_status);
        row["testStatus"] = json!(status);
        row["authType"] = json!(row["authType"].as_str().unwrap_or_default());
        row["priority"] = json!(row["priority"].as_i64().unwrap_or_default());
        row["backoffLevel"] = json!(row["backoffLevel"].as_i64().unwrap_or_default());
        row["errorCode"] = json!(row["errorCode"].as_str().map(category));
        row["cooldownRemainingMs"] = json!(ms);
        row["isCoolingDown"] = json!(ms > 0);
        row["breaker"] = breaker.clone();
        row["lockouts"] = json!(locked);
        row["rotation"] = Value::Null;
        connections.push(row);
    }
    let capped = total > 1000 || (total == 1000 && degraded.contains(&"count"));
    Ok(
        json!({"connections":connections,"breakers":breakers,"window":{"sinceMs":since,"untilMs":now,"now":now},
        "meta":{"totalConnections":total,"coolingDownCount":cooling,"unhealthyBreakerCount":unhealthy,"countsCapped":capped,"degraded":degraded}}),
    )
}

pub(super) async fn handle(
    State(app): State<App>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let (window, provider) = match query(q) {
        Ok(args) => args,
        Err(msg) => return cooldowns::bad(msg),
    };
    let locks = app.server.as_ref().unwrap().model_locks.lock().await.list();
    match app
        .store
        .run(move |db| overview(db, provider, window, locks))
        .await
    {
        Ok(data) => Json(data).into_response(),
        Err(e) => internal(e),
    }
}
