use super::*;
use chrono::{DateTime, TimeDelta};
use forecast::{Quotas, duration, round};
mod autopilot;
mod availability;
mod health;
mod scoring;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/usage/combo-forecast", get(handle))
        .route("/api/usage/combo-health", get(handle))
        .route("/api/usage/combo-health-dashboard", get(handle))
        .route("/api/usage/combo-health-autopilot", get(handle))
        .route("/api/usage/combo-scoring-inspector", get(handle))
}

fn strval(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or_default()
}

fn found<'a>(report: &'a Value, c: &Value) -> &'a Value {
    items(&report["combos"])
        .iter()
        .find(|r| r["comboId"] == c["comboId"])
        .unwrap_or(&Value::Null)
}

pub(super) struct Snapshot<'a> {
    pub(super) db: &'a Connection,
    pub(super) selected: Vec<&'a Value>,
    pub(super) all: BTreeMap<&'a str, &'a Value>,
    pub(super) quotas: Quotas,
    pub(super) range: &'a str,
    pub(super) horizon: &'a str,
    pub(super) since: String,
    pub(super) now: DateTime<Utc>,
    locks: &'a Value,
}

impl Snapshot<'_> {
    fn stamp(&self) -> String {
        self.now.to_rfc3339_opts(SecondsFormat::Millis, true)
    }
}

fn error(dashboard: bool, status: u16, message: &str) -> Response {
    if !dashboard {
        return reply(status, json!({"error":message}));
    }
    let (kind, code) = match status {
        400 => ("invalid_request_error", "bad_request"),
        404 => ("invalid_request_error", "model_not_found"),
        _ => ("server_error", "internal_server_error"),
    };
    reply(
        status,
        json!({"error":{"message":message,"type":kind,"code":code}}),
    )
}
const UUID: &str = "^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$";
static VALID: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::RegexBuilder::new(UUID)
        .case_insensitive(true)
        .build()
        .unwrap()
});
static DASH_ID: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::RegexBuilder::new(&format!(
        "{}|^00000000-0000-0000-0000-000000000000$|^ffffffff-ffff-ffff-ffff-ffffffffffff$",
        UUID.replace("[1-5]", "[1-8]")
    ))
    .case_insensitive(true)
    .build()
    .unwrap()
});
fn build(db: &Connection, path: &str, q: &Params, locks: &Value) -> Result<Response> {
    let dashboard = path == "health-dashboard";
    let forecast_only = path == "forecast";
    let health_only = path == "health";
    let auto = path == "health-autopilot";
    let invalid = |msg: &str| Ok(error(dashboard, 400, msg));
    let query = |key: &str| q.get(key).map(String::as_str).filter(|s| !s.is_empty());
    let range = query("range").unwrap_or(if health_only {
        ""
    } else if forecast_only {
        "7d"
    } else {
        "24h"
    });
    let Some(start) = duration(range) else {
        return invalid(r#"Invalid option: expected one of "1h"|"24h"|"7d"|"30d""#);
    };
    let horizon = if health_only {
        "30d"
    } else {
        query("horizon").unwrap_or("30d")
    };
    if duration(horizon).is_none_or(|d| d < forecast::DAY) {
        return invalid(r#"Invalid option: expected one of "24h"|"7d"|"30d""#);
    }
    let id = query("comboId");
    if let Some(id) = id {
        if dashboard && !DASH_ID.is_match(id) {
            return invalid("Invalid UUID");
        }
        if !dashboard && !VALID.is_match(id) {
            return invalid(&format!("Invalid string: must match pattern /{UUID}/i"));
        }
    }
    let task = query("taskType").unwrap_or("default").trim();
    if dashboard || path == "scoring-inspector" {
        if task.is_empty() {
            return invalid("Too small: expected string to have >=1 characters");
        }
        if task.encode_utf16().count() > 64 {
            return invalid("Too big: expected string to have <=64 characters");
        }
    }
    if auto
        && ["includeHealthy", "includeActions"]
            .iter()
            .any(|k| query(k).is_some_and(|s| !matches!(s, "true" | "false")))
    {
        return invalid(r#"Invalid option: expected one of "true"|"false""#);
    }
    let tx = db.unchecked_transaction()?;
    let source = rows(&tx)?;
    let selected: Vec<_> = source
        .iter()
        .filter(|c| id.is_none_or(|id| c["id"] == id))
        .collect();
    if id.is_some() && (selected.is_empty() || auto && selected[0]["isActive"] == false) {
        return Ok(error(dashboard, 404, "Combo not found"));
    }
    let now = Utc::now();
    let since = (now - TimeDelta::milliseconds(start)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let snap = Snapshot {
        db: &tx,
        selected,
        all: source
            .iter()
            .filter_map(|c| Some((c["name"].as_str()?, c)))
            .collect(),
        quotas: Quotas::load(&tx, &since)?,
        since,
        range,
        horizon,
        now,
        locks,
    };
    if forecast_only {
        return Ok(reply(200, forecast::project(&snap)?));
    }
    let available = availability::Inventory::load(&snap)?;
    let health = health::report(&snap, &available)?;
    if health_only {
        return Ok(reply(200, health));
    }
    let forecast = match forecast::project(&snap) {
        Ok(f) => f,
        Err(_) if dashboard => {
            return Ok(reply(
                200,
                json!({
                    "health": health,
                    "forecast": null,
                    "autopilot": null,
                    "scoring": null,
                    "errors": {
                        "forecast": "Failed to fetch combo forecast data",
                        "autopilot": "Combo forecast data unavailable",
                        "scoring": "Combo forecast data unavailable"
                    }
                }),
            ));
        }
        Err(e) => return Err(e),
    };
    let mut errors = json!({});
    let autopilot = match autopilot::report(
        &snap,
        &health,
        &forecast,
        !auto || query("includeHealthy") == Some("true"),
        dashboard || auto && query("includeActions") != Some("false"),
    ) {
        Ok(a) => a,
        Err(_) if dashboard => {
            errors["autopilot"] = json!("Failed to fetch combo health autopilot data");
            Value::Null
        }
        Err(e) => return Err(e),
    };
    if auto {
        return Ok(reply(200, autopilot));
    }
    let scoring = match scoring::report(&snap, &available, &health, &forecast, &autopilot, task) {
        Ok(s) => s,
        Err(_) if dashboard => {
            errors["scoring"] = json!("Failed to fetch intelligent scoring inspector data");
            Value::Null
        }
        Err(e) => return Err(e),
    };
    Ok(reply(
        200,
        if dashboard {
            json!({"health":health,"forecast":forecast,"autopilot":autopilot,"scoring":scoring,"errors":errors})
        } else {
            scoring
        },
    ))
}

async fn handle(
    State(app): State<App>,
    uri: Uri,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    let Some(server) = app.server.as_ref() else {
        return unsupported();
    };
    // URLSearchParams.get returns the first occurrence of a repeated key.
    let q: Params = pairs.into_iter().rev().collect();
    let locks = server.model_locks.lock().await.observations();
    let path = uri
        .path()
        .trim_start_matches("/api/usage/combo-")
        .to_owned();
    let message = match path.as_str() {
        "health" => "Failed to fetch combo health",
        "forecast" => "Failed to build combo forecast",
        "health-dashboard" => "Failed to build combo health dashboard",
        "health-autopilot" => "Failed to build combo health autopilot report",
        _ => "Failed to build combo scoring inspector",
    };
    let dashboard = path == "health-dashboard";
    app.store
        .run(move |db| build(db, &path, &q, &locks))
        .await
        .unwrap_or_else(|_| error(dashboard, 500, message))
}
