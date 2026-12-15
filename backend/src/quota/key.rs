// Legacy per-key ceilings are independent from shared quota plans.
use super::*;
use axum::body::Bytes;
use chrono::{DateTime, Datelike};
const WINDOW: i64 = 60_000;
const TPM: &str = "key-quota:tpm";
const RPM: &str = "key-quota:rpm";
#[derive(Default)]
struct Limits {
    tpm: Option<f64>,
    rpm: Option<f64>,
    monthly: Option<f64>,
}
impl Limits {
    fn load(db: &Connection, key: &str) -> Result<Self> {
        Ok(db.query_row("SELECT tpm_limit,rpm_limit,monthly_amount_usd FROM api_key_quota_limits WHERE api_key_id=?",[key],|r|{
            let positive=|i:usize|r.get::<_,Option<f64>>(i).map(|v|v.filter(|n|*n>0.));
            Ok(Self{tpm:positive(0)?,rpm:positive(1)?,monthly:positive(2)?})
        }).optional()?.unwrap_or_default())
    }
    fn enabled(&self) -> bool {
        self.tpm.is_some() || self.rpm.is_some() || self.monthly.is_some()
    }
    fn view(&self, key: &str) -> Value {
        json!({"apiKeyId":key,"tpmLimit":self.tpm,"rpmLimit":self.rpm,"monthlyAmountUsd":self.monthly})
    }
}
fn month(now: DateTime<Utc>) -> DateTime<Utc> {
    now.date_naive()
        .with_day(1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
}
fn iso(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn total(db: &Connection, id: &str, now: DateTime<Utc>) -> Result<f64> {
    Ok(db.query_row("SELECT coalesce((SELECT sum(amount_usd) FROM request_cost_ledger WHERE api_key_id=?1 AND timestamp>=?2 AND success=1),0)
        +coalesce((SELECT amount_usd FROM native_private_monthly_spend WHERE api_key_id=?1 AND month=?2),0)",params![id,iso(month(now))],|r|r.get(0))?)
}
fn counts(db: &Connection, id: &str, now: i64) -> Result<(f64, f64)> {
    let bucket = now / WINDOW;
    let prev = 1. - (now % WINDOW) as f64 / WINDOW as f64;
    let mut stmt=db.prepare_cached("SELECT dimension_key,bucket_index,consumed FROM api_key_quota_counters WHERE api_key_id=? AND bucket_index BETWEEN ? AND ?")?;
    let mut result = (0., 0.);
    let mut rows = stmt.query(params![id, bucket - 1, bucket])?;
    while let Some(row) = rows.next()? {
        let weight = if row.get::<_, i64>(1)? == bucket {
            1.
        } else {
            prev
        };
        let value = weight * row.get::<_, f64>(2)?;
        match row.get::<_, String>(0)?.as_str() {
            TPM => result.0 += value,
            RPM => result.1 += value,
            _ => {}
        }
    }
    Ok(result)
}
fn exceeds(value: f64, limit: Option<f64>) -> bool {
    limit.is_some_and(|n| value >= n)
}
fn status(db: &Connection, id: &str) -> Result<Value> {
    let limits = Limits::load(db, id)?;
    let now = Utc::now();
    let ms = now.timestamp_millis();
    let (tokens, requests) = counts(db, id, ms)?;
    let usd = total(db, id, now)?;
    let reset = DateTime::from_timestamp_millis((ms / WINDOW + 1) * WINDOW).unwrap();
    Ok(
        json!({"enabled":limits.enabled(),"limits":limits.view(id),"counters":{"tpmUsed":tokens,"rpmUsed":requests,"monthlyAmountUsd":usd},
        "tpmExceeded":exceeds(tokens,limits.tpm),"rpmExceeded":exceeds(requests,limits.rpm),"monthlyExceeded":exceeds(usd,limits.monthly),
        "windowResetAtIso":iso(reset)}),
    )
}
pub(crate) fn denial(db: &Connection, id: &str) -> Result<Option<&'static str>> {
    let limits = Limits::load(db, id)?;
    if !limits.enabled() {
        return Ok(None);
    }
    let now = Utc::now();
    if limits.tpm.is_some() || limits.rpm.is_some() {
        let (tokens, requests) = counts(db, id, now.timestamp_millis())?;
        if exceeds(tokens, limits.tpm) {
            return Ok(Some("Token-per-minute quota exceeded for this API key"));
        }
        if exceeds(requests, limits.rpm) {
            return Ok(Some("Request-per-minute quota exceeded for this API key"));
        }
    }
    if limits.monthly.is_some() {
        if exceeds(total(db, id, now)?, limits.monthly) {
            return Ok(Some("Monthly USD quota exceeded for this API key"));
        }
        let unknown:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM key_value WHERE namespace='keyQuotaUnpricedUsage' AND key=? AND value=?)",params![id,month(now).timestamp_millis().to_string()],|r|r.get(0))?;
        if unknown && !flags::disabled_by_default(db, "USAGE_LIMIT_IGNORE_UNPRICED")? {
            return Ok(Some(
                "Monthly USD quota cannot be enforced: a model without a price was used this month",
            ));
        }
    }
    Ok(None)
}
pub(crate) fn record(
    db: &Connection,
    id: &str,
    tokens: u64,
    private: bool,
    price: Option<f64>,
) -> Result<()> {
    let now = Utc::now();
    let ms = now.timestamp_millis();
    let bucket = ms / WINDOW;
    let mut increment=db.prepare_cached("INSERT INTO api_key_quota_counters(api_key_id,dimension_key,bucket_index,consumed,updated_at) VALUES(?,?,?,?,?)
        ON CONFLICT(api_key_id,dimension_key,bucket_index) DO UPDATE SET consumed=consumed+excluded.consumed,updated_at=excluded.updated_at")?;
    let mut purge=db.prepare_cached("DELETE FROM api_key_quota_counters WHERE rowid IN (SELECT rowid FROM api_key_quota_counters WHERE api_key_id=? AND dimension_key=? AND bucket_index<? LIMIT 1000)")?;
    for (dimension, n) in [(TPM, tokens), (RPM, 1)] {
        if n > 0 {
            increment.execute(params![id, dimension, bucket, n, ms])?;
            purge.execute(params![id, dimension, bucket - 1])?;
        }
    }
    match price {
        None if tokens > 0 => {
            db.execute("INSERT OR REPLACE INTO key_value(namespace,key,value) SELECT 'keyQuotaUnpricedUsage',api_key_id,?
                FROM api_key_quota_limits WHERE api_key_id=? AND monthly_amount_usd>0",params![month(now).timestamp_millis().to_string(),id])?;
        }
        Some(amount) if private && amount > 0. => {
            db.execute("INSERT INTO native_private_monthly_spend(api_key_id,month,amount_usd) VALUES(?,?,?)
                ON CONFLICT(api_key_id) DO UPDATE SET amount_usd=excluded.amount_usd+CASE WHEN month=excluded.month THEN amount_usd ELSE 0 END,month=excluded.month",
                params![id,iso(month(now)),amount])?;
        }
        _ => {}
    }
    Ok(())
}

fn invalid(details: Value) -> Box<Response> {
    Box::new(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{"message":"Invalid request","details":details}})),
        )
            .into_response(),
    )
}
fn coerce(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.),
        Value::String(s) if s.trim().is_empty() => Some(0.),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(u8::from(*b) as f64),
        Value::Array(a) if a.is_empty() => Some(0.),
        Value::Array(a) if a.len() == 1 && !a[0].is_boolean() => coerce(&a[0]),
        _ => v.as_f64(),
    }
}
const FIELDS: [&str; 3] = ["tpmLimit", "rpmLimit", "monthlyAmountUsd"];
fn parse(raw: &[u8]) -> Result<(String, Value), Box<Response>> {
    let mut body: Value = serde_json::from_slice(raw)
        .map_err(|_| invalid(json!([{"field":"body","message":"Invalid JSON body"}])))?;
    if !body.is_object() {
        let m = validation::field(&json!({"type":"object"}), Some(&body)).unwrap_err();
        return Err(invalid(json!([{"field":"","message":m}])));
    }
    let mut errors = vec![];
    let id = body["apiKeyId"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if id.is_empty() {
        let msg = validation::field(&json!({"type":"string"}), body.get("apiKeyId"))
            .err()
            .unwrap_or_else(|| "apiKeyId is required".into());
        errors.push(json!({"field":"apiKeyId","message":msg}));
    }
    for field in FIELDS {
        let Some(v) = body.get(field) else {
            continue;
        };
        let msg = match coerce(v) {
            Some(n) if n.is_finite() && n >= 0. => {
                body[field] = json!((n > 0.).then_some(n));
                continue;
            }
            Some(n) if n < 0. => "Too small: expected number to be >=0",
            _ => "Invalid input: expected number, received NaN",
        };
        errors.push(json!({"field":field,"message":msg}));
    }
    if !errors.is_empty() {
        return Err(invalid(json!(errors)));
    }
    Ok((id, body))
}

pub(super) async fn handle(
    State(app): State<App>,
    method: Method,
    Query(mut query): Query<QueryMap>,
    raw: Bytes,
) -> Response {
    let (id, body) = if method == Method::POST {
        match parse(&raw) {
            Ok(v) => v,
            Err(r) => return *r,
        }
    } else if let Some(id) = query.remove("apiKeyId").filter(|s| !s.is_empty()) {
        (id, Value::Null)
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"apiKeyId query param is required"})),
        )
            .into_response();
    };
    let result=app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        if method==Method::GET{return Ok(Json(status(&tx,&id)?).into_response());}
        tx.execute("DELETE FROM key_value WHERE namespace='keyQuotaUnpricedUsage' AND key=?",[&id])?;
        let mut out=json!({"success":true,"apiKeyId":id});
        if method==Method::DELETE{
            tx.execute("DELETE FROM api_key_quota_limits WHERE api_key_id=?",[&id])?;
            tx.execute("DELETE FROM api_key_quota_counters WHERE api_key_id=?",[&id])?;
        }else{
            let mut limits=Limits::load(&tx,&id)?;
            for (name,target) in FIELDS.into_iter().zip([&mut limits.tpm,&mut limits.rpm,&mut limits.monthly]){
                if let Some(v)=body.get(name){*target=v.as_f64();}
            }
            tx.execute("INSERT OR REPLACE INTO api_key_quota_limits(api_key_id,tpm_limit,rpm_limit,monthly_amount_usd) VALUES(?,?,?,?)",
                params![id,limits.tpm,limits.rpm,limits.monthly])?;
            out["limits"]=limits.view(&id);
        }
        tx.commit()?;
        Ok(Json(out).into_response())
    }).await;
    result.unwrap_or_else(internal)
}
