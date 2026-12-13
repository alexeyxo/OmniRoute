// Token limits are independent of RPM/TPM and of shared pool allocations.
use super::*;
use axum::body::Bytes;
use chrono::DateTime;
use rusqlite::Row;
mod counter;
pub(crate) use counter::{check, record};

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Limit {
    id: String,
    api_key_id: String,
    scope_type: String,
    scope_value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    metric: Option<String>,
    token_limit: i64,
    reset_interval: String,
    reset_time: String,
    enabled: bool,
    created_at: String,
    updated_at: String,
}
impl Limit {
    fn row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            api_key_id: r.get("api_key_id")?,
            scope_type: r.get("scope_type")?,
            scope_value: r.get("scope_value")?,
            metric: r
                .get::<_, Option<String>>("metric")?
                .filter(|m| m != "total"),
            token_limit: r.get("token_limit")?,
            reset_interval: r.get("reset_interval")?,
            reset_time: r
                .get::<_, Option<String>>("reset_time")?
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "00:00".into()),
            enabled: r.get("enabled")?,
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
        })
    }
    fn window(&self, now: DateTime<Utc>) -> (i64, i64) {
        billing::token_window(now, &self.reset_interval, &self.reset_time)
    }
}

pub(crate) fn enabled(db: &Connection, key: &str) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM api_key_token_limits WHERE api_key_id=? AND enabled=1)",
        )?
        .query_row([key], |r| r.get(0))?)
}

fn list(db: &Connection, key: &str) -> Result<Response> {
    let mut stmt=db.prepare("SELECT * FROM api_key_token_limits WHERE api_key_id=?
        ORDER BY CASE scope_type WHEN 'model' THEN 0 WHEN 'provider' THEN 1 ELSE 2 END, scope_value")?;
    let now = Utc::now();
    let mut limits = vec![];
    for item in stmt.query_map([key], Limit::row)? {
        let limit = item?;
        let (start, end) = limit.window(now);
        let used = limit.usage(db, start, end)?;
        let mut view = json!(limit);
        view["windowStart"] = json!(start.to_string());
        view["periodStartAt"] = json!(start);
        view["nextResetAt"] = json!(end);
        view["tokensUsed"] = json!(used);
        view["remaining"] = json!((limit.token_limit - used).max(0));
        limits.push(view);
    }
    Ok(ok(json!({"apiKeyId":key,"limits":limits})))
}

fn amount(val: &Value) -> Result<i64, &'static str> {
    let n = match val {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        _ => return Err("Invalid input"),
    };
    if !n.is_finite() {
        return Err("Invalid input: expected number, received NaN");
    }
    if n.fract() != 0. {
        return Err("tokenLimit must be an integer");
    }
    if n < 0. {
        return Err("Too small: expected number to be >=0");
    }
    if n > 9_007_199_254_740_991. {
        return Err("Too big: expected int to be <=9007199254740991");
    }
    Ok(n as i64)
}

fn parse(raw: &[u8]) -> Result<Value, Box<Response>> {
    let mut data: Value =
        serde_json::from_slice(raw).map_err(|_| Box::new(reject(400, "Invalid JSON body")))?;
    let invalid = |details: Vec<Value>| {
        Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid request","details":details}})),
            )
                .into_response(),
        )
    };
    if let Err(message) = validation::field(&json!({"type":"object"}), Some(&data)) {
        return Err(invalid(vec![json!({"field":"","message":message})]));
    }
    let mut errors = vec![];
    let mut issue =
        |field: &str, message: &str| errors.push(json!({"field":field,"message":message}));
    let mut refine = true;
    for (field, schema, default) in [
        ("id", json!({"type":"string"}), None),
        ("apiKeyId", json!({"type":"string"}), None),
        (
            "scopeType",
            json!({"enum":["model","provider","global"]}),
            None,
        ),
        ("scopeValue", json!({"type":"string"}), Some(json!(""))),
        ("metric", json!({"enum":["total","input","output"]}), None),
        ("tokenLimit", Value::Null, None),
        (
            "resetInterval",
            json!({"enum":["daily","weekly","monthly"]}),
            Some(json!("monthly")),
        ),
        ("resetTime", json!({"type":"string"}), Some(json!("00:00"))),
        ("enabled", json!({"type":"boolean"}), Some(json!(true))),
    ] {
        if data.get(field).is_none() {
            if let Some(v) = default {
                data[field] = v;
            } else if matches!(field, "id" | "metric") {
                continue;
            }
        }
        if field == "tokenLimit" {
            match amount(&data[field]) {
                Ok(n) => data[field] = json!(n),
                Err(msg) => {
                    issue(field, msg);
                    refine &= msg.starts_with("Too small");
                }
            }
            continue;
        }
        if let Err(msg) = validation::field(&schema, data.get(field)) {
            issue(field, &msg);
            refine = false;
            continue;
        }
        if let Some(s) = data[field].as_str()
            && schema["type"] == "string"
        {
            let s = s.trim();
            match field {
                "id" if s.is_empty() => {
                    issue(field, "Too small: expected string to have >=1 characters")
                }
                "apiKeyId" if s.is_empty() => issue(field, "apiKeyId is required"),
                "resetTime"
                    if s.len() != 5
                        || !s.bytes().enumerate().all(|(i, c)| {
                            if i == 2 {
                                c == b':'
                            } else {
                                c.is_ascii_digit()
                            }
                        }) =>
                {
                    issue(field, "resetTime must be in HH:MM format")
                }
                _ => {}
            }
            data[field] = json!(s);
        }
    }
    if refine {
        if data["tokenLimit"] == 0 && data["metric"] != "input" && data["metric"] != "output" {
            issue(
                "tokenLimit",
                "A total token limit must be greater than zero",
            );
        }
        if data["scopeType"] != "global" && data["scopeValue"] == "" {
            issue(
                "scopeValue",
                "scopeValue is required unless scopeType is 'global'",
            );
        }
    }
    if !errors.is_empty() {
        return Err(invalid(errors));
    }
    if data["scopeType"] == "global" {
        data["scopeValue"] = json!("");
    }
    Ok(data)
}

fn upsert(db: &Connection, data: &Value) -> Result<Response> {
    let key = data["apiKeyId"].as_str().unwrap();
    let scope = data["scopeType"].as_str().unwrap();
    let value = data["scopeValue"].as_str().unwrap();
    let period = data["resetInterval"].as_str().unwrap();
    let metric = data["metric"].as_str();
    let id = if let Some(id) = data["id"].as_str() {
        let Some(old) = db
            .query_row(
                "SELECT metric FROM api_key_token_limits WHERE id=? AND api_key_id=?",
                params![id, key],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(reject(404, "Token limit not found."));
        };
        let metric = metric.unwrap_or(&old);
        let clash=db.query_row("SELECT EXISTS(SELECT 1 FROM api_key_token_limits WHERE api_key_id=? AND scope_type=? AND scope_value=? AND reset_interval=? AND metric=? AND id<>?)",
            params![key,scope,value,period,metric,id],|r|r.get::<_,bool>(0))?;
        if clash {
            return Ok(reject(
                409,
                &format!(
                    "This key already has a {} {} token limit for that metric.",
                    period, scope
                ),
            ));
        }
        db.execute("UPDATE api_key_token_limits SET scope_type=?,scope_value=?,metric=?,token_limit=?,reset_interval=?,reset_time=?,enabled=?,updated_at=datetime('now') WHERE id=?",
            params![scope,value,metric,data["tokenLimit"].as_i64(),period,data["resetTime"].as_str(),data["enabled"].as_bool(),id])?;
        if old != metric {
            db.execute("DELETE FROM api_key_token_counters WHERE limit_id=?", [id])?;
        }
        id.to_owned()
    } else {
        db.query_row("INSERT INTO api_key_token_limits(id,api_key_id,scope_type,scope_value,metric,token_limit,reset_interval,reset_time,enabled)
            VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(api_key_id,scope_type,scope_value,reset_interval,metric)
            DO UPDATE SET token_limit=excluded.token_limit,reset_time=excluded.reset_time,enabled=excluded.enabled,updated_at=datetime('now') RETURNING id",
            params![Uuid::new_v4().to_string(),key,scope,value,metric.unwrap_or("total"),data["tokenLimit"].as_i64(),period,data["resetTime"].as_str(),data["enabled"].as_bool()],|r|r.get(0))?
    };
    let limit = db.query_row(
        "SELECT * FROM api_key_token_limits WHERE id=?",
        [id],
        Limit::row,
    )?;
    Ok(ok(json!({"success":true,"limit":limit})))
}
pub(super) async fn handle(
    State(app): State<App>,
    method: Method,
    Query(query): Query<QueryMap>,
    raw: Bytes,
) -> Response {
    let data = if method == Method::POST {
        match parse(&raw) {
            Ok(v) => v,
            Err(r) => return *r,
        }
    } else {
        Value::Null
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let response = if method == Method::POST {
                upsert(&tx, &data)?
            } else if method == Method::DELETE {
                let Some(id) = query.get("id").filter(|s| !s.is_empty()) else {
                    return Ok(reject(400, "id query param is required"));
                };
                tx.execute("DELETE FROM api_key_token_counters WHERE limit_id=?", [id])?;
                tx.execute(
                    "DELETE FROM api_key_token_limit_reset_logs WHERE limit_id=?",
                    [id],
                )?;
                let deleted = tx.execute("DELETE FROM api_key_token_limits WHERE id=?", [id])? > 0;
                (
                    if deleted {
                        StatusCode::OK
                    } else {
                        StatusCode::NOT_FOUND
                    },
                    Json(json!({"success":deleted})),
                )
                    .into_response()
            } else {
                let Some(key) = query.get("apiKeyId").filter(|s| !s.is_empty()) else {
                    return Ok(reject(400, "apiKeyId query param is required"));
                };
                list(&tx, key)?
            };
            tx.commit()?;
            Ok(response)
        })
        .await
        .unwrap_or_else(internal)
}
