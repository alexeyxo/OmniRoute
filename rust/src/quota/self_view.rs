//! Personal quota projections and consent. Opaque pool references are bound to the requesting key.
use super::*;
use axum::body::Bytes;
use hmac::{Hmac, Mac};
use sha2::Sha256;
fn reference(secret: &str, key: &str, id: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(json!(["quota-pool-ref:v1", key, id]).to_string().as_bytes());
    format!("qpr_{}", hex::encode(&mac.finalize().into_bytes()[..16]))
}
fn failure(n: u16, msg: &str) -> Response {
    (
        StatusCode::from_u16(n).unwrap(),
        Json(native::relay::error_body(n, msg)),
    )
        .into_response()
}
pub(super) async fn handle(
    State(app): State<App>,
    Path(p): Path<String>,
    policy: Option<axum::Extension<keys::Policy>>,
    m: Method,
    body: Bytes,
) -> Response {
    let p = catalog::provider_id(&p.trim().to_ascii_lowercase()).to_lowercase();
    let secret = app
        .server
        .as_ref()
        .map(|server| server.quota_reference_secret.clone())
        .unwrap_or_default();
    let mut response = app.store.run(move |db| {
            if !flags::disabled_by_default(db, "QUOTA_SELF_PANEL")? {
                return Ok(failure(404, "Not found"));
            }
            let Some(axum::Extension(k)) = policy else {
                return Ok(failure(401, "Unauthorized"));
            };
            if secret.trim().is_empty() {
                return Ok(failure(503, "Quota pool reference secret unavailable"));
            }
            let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
            let key = tx.query_row(
                "SELECT scopes,allowed_models,expires_at,allowed_connections FROM api_keys WHERE id=?",
                [&k.id],
                keys::row,
            )?;
            let scope = |s: &str| {
                key["scopes"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!(s)))
            };
            if !scope("self:usage") {
                return Ok(failure(403, "API key lacks the self:usage scope"));
            }
            if !(1..=64).contains(&p.len())
                || !p.as_bytes()[0].is_ascii_alphanumeric()
                || !p
                    .bytes()
                    .all(|x| x.is_ascii_alphanumeric() || b"._-".contains(&x))
            {
                return Ok(failure(400, "Invalid provider"));
            }
            let ids=tx.prepare("SELECT p.id FROM quota_allocations a JOIN quota_pools p ON a.pool_id=p.id JOIN provider_connections c ON c.id=p.connection_id WHERE a.api_key_id=? AND lower(c.provider)=? ORDER BY p.created_at,p.name")?.query_map(params![k.id,p],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut selected = vec![];
            for id in ids {
                let pool = pools::find(&tx, &id)?.unwrap();
                if let Some(allowed) = key["allowedConnections"]
                    .as_array()
                    .filter(|a| !a.is_empty())
                    && pool["connectionIds"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|c| !allowed.contains(c))
                {
                    continue;
                }
                selected.push((reference(&secret, &k.id, &id), pool))
            }
            let ts = Utc::now().timestamp_millis();
            if m == Method::PATCH
                && let Some(r) = change(&tx, &k.id, &mut selected, &body, ts)?
            {
                tx.commit()?;
                return Ok(r);
            }
            let mut pools = vec![];
            let mut schedules=vec![];
            let mut caps=vec![];
            for (r, pool) in selected {
                let id=pool["id"].as_str().unwrap();
                if let Some(schedule)=schedule_block(&tx,id,&r,ts)?{schedules.push(schedule)}
                let mut stmt=tx.prepare("SELECT model,cap_unit,cap_value FROM quota_allocation_model_caps WHERE pool_id=? AND api_key_id=? ORDER BY model")?;
                for row in stmt.query_map(params![id,k.id],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,f64>(2)?)))?{
                    let (model,unit,cap)=row?;
                    if !cap.is_finite()||cap<=f64::EPSILON{continue}
                    let used=usage::consumed(&tx,&format!("{id}:model:{model}"),&unit,"hourly",ts)?.get(&k.id).copied().unwrap_or_default();
                    caps.push(json!({"pool":r,"model":model,"unit":unit,"window":"hourly","cap":cap,"consumed":used,"reached":used>=cap}));
                }
                pools.push(view(
                    &tx,
                    &pool,
                    &k.id,
                    &p,
                    &r,
                    scope("self:account-quota"),
                    ts,
                )?)
            }
            tx.commit()?;
            let models = key["allowedModels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str())
                .filter(|m| !m.contains('*') && (!m.contains('/') || m.starts_with(&format!("{p}/"))))
                .collect::<Vec<_>>();
            Ok(ok(
                json!({"provider":p,"generatedAt":now(),"pools":pools,"expiresAt":key["expiresAt"],"availableModels":models,"apiBaseUrl":null,"blocks":{"schedules":schedules,"modelCaps":caps}}),
            ))
    }).await.unwrap_or_else(internal);
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    response
}
fn change(
    db: &Connection,
    key: &str,
    selected: &mut [(String, Value)],
    body: &[u8],
    ts: i64,
) -> Result<Option<Response>> {
    let recent = db
        .query_row(
            "SELECT value FROM key_value WHERE namespace='self_lending' AND key=?",
            [key],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let mut recent = recent
        .and_then(|s| serde_json::from_str::<Vec<i64>>(&s).ok())
        .unwrap_or_default();
    recent.retain(|t| *t > ts - 60000);
    if recent.len() >= 20 {
        let mut r = failure(429, "Too many lending changes. Retry later.");
        r.headers_mut()
            .insert("retry-after", HeaderValue::from_static("60"));
        return Ok(Some(r));
    }
    recent.push(ts);
    db.execute(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('self_lending',?,?)",
        params![key, json!(recent).to_string()],
    )?;
    let bad = || {
        Some(failure(
            400,
            "Body must be { pool, lendingPercent, lendingUntil }. lendingPercent is an integer from 0 to 100.",
        ))
    };
    let v: Value = if body.len() <= 4096 {
        serde_json::from_slice(body).unwrap_or_default()
    } else {
        Value::Null
    };
    let Some(percent) = v["lendingPercent"].as_u64().filter(|n| *n <= 100) else {
        return Ok(bad());
    };
    let until = v["lendingUntil"].as_i64();
    let target = v["pool"].as_str().unwrap_or_default();
    if !target.strip_prefix("qpr_").is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    }) || v
        .as_object()
        .unwrap()
        .keys()
        .any(|k| !matches!(k.as_str(), "pool" | "lendingPercent" | "lendingUntil"))
        || (!v["lendingUntil"].is_null() && until.is_none_or(|t| t > 8_640_000_000_000_000))
    {
        return Ok(bad());
    }
    let until = until.filter(|_| percent > 0);
    if let Some(t) = until
        && t <= ts
    {
        return Ok(Some(failure(
            400,
            if t < 100_000_000_000 {
                "lendingUntil must be a Unix time in milliseconds"
            } else {
                "lendingUntil must be in the future"
            },
        )));
    }
    let Some((_, pool)) = selected.iter_mut().find(|(r, _)| r == target) else {
        return Ok(Some(failure(404, "Pool not found")));
    };
    if percent > 0 && pool["borrowMode"] != "consent" {
        return Ok(Some(failure(403, "Lending is not enabled for this pool")));
    }
    let id = pool["id"].as_str().unwrap();
    db.execute("UPDATE quota_allocations SET lending_percent=?,lending_until=? WHERE pool_id=? AND api_key_id=?", params![percent, until, id, key])?;
    db.execute(
        "INSERT INTO audit_log(action,target,resource_type,details) VALUES('quota.lending.changed',?,'quota_pool',?)",
        params![
            id,
            json!({"apiKeyId":key,"lendingPercent":percent,"lendingUntil":until}).to_string()
        ],
    )?;
    *pool = pools::find(db, id)?.unwrap();
    Ok(None)
}
fn view(
    db: &Connection,
    pool: &Value,
    key: &str,
    provider: &str,
    r: &str,
    visible: bool,
    ts: i64,
) -> Result<Value> {
    let id = pool["id"].as_str().unwrap();
    let list = pool["allocations"].as_array().unwrap();
    let index = list.iter().position(|a| a["apiKeyId"] == key).unwrap();
    let a = &list[index];
    let weight = usage::weights(pool)[index];
    let lend = a["lendingPercent"].as_i64().unwrap_or_default();
    let active = pool["borrowMode"] == "consent"
        && lend > 0
        && a["lendingUntil"].as_i64().is_none_or(|t| t > ts);
    let cap = a["capValue"]
        .as_f64()
        .map(|v| json!({"unit":a["capUnit"],"value":v}));
    let members = pool["connectionIds"].as_array().unwrap();
    let mut accounts: Vec<_> = members
        .iter()
        .enumerate()
        .map(|(i, _)| json!({"slot":i+1,"label":format!("Account {}",i+1),"dimensions":[]}))
        .collect();
    let mut dims = vec![];
    let plan = resolve(db, pool["connectionId"].as_str().unwrap(), provider)?;
    for d in plan["dimensions"].as_array().into_iter().flatten() {
        let unit = d["unit"].as_str().unwrap_or_default();
        let window = d["window"].as_str().unwrap_or_default();
        let limit = d["limit"].as_f64().unwrap_or_default();
        let dimension = |limit: f64, used: Option<f64>, total: f64| {
            let fair = weight * limit / 100.;
            let mut v = json!({"unit":unit,"window":window,"limit":limit,"yourShare":{"fairShare":fair,"consumed":used,"remaining":used.map(|x|(fair-x).max(0.)),"status":"ok"}});
            if used.is_none() {
                v["yourShare"]["status"] = json!("unavailable");
                v["yourShare"]["reason"] = json!("window_not_reported")
            }
            if visible {
                v[if unit == "percent" {
                    "account"
                } else {
                    "total"
                }] = json!({"used":used.map(|_|total),"status":v["yourShare"]["status"]})
            }
            v
        };
        if unit == "percent" {
            for (conn, entry) in members.iter().zip(accounts.iter_mut()) {
                let c = conn.as_str().unwrap();
                let account = usage::account(db, pool, c, window, limit, ts)?;
                let used = account.own.get(key).copied().filter(|_| {
                    usage::signal(db, c, window, ts).is_ok_and(|(_, reset)| reset.is_some())
                });
                entry["dimensions"].as_array_mut().unwrap().push(dimension(
                    limit,
                    used,
                    account.summary["consumedTotal"]
                        .as_f64()
                        .unwrap_or_default(),
                ))
            }
        } else {
            let values = usage::consumed(db, id, unit, window, ts)?;
            let limit = limit * members.len() as f64;
            let mut dim = dimension(
                limit,
                Some(*values.get(key).unwrap_or(&0.)),
                values.values().sum(),
            );
            if pool["borrowMode"] == "consent" {
                dim["yourShare"]["borrowAvailable"] =
                    if matches!(a["policy"].as_str(), Some("soft" | "burst")) {
                        Value::Null
                    } else {
                        json!(enforce::borrow(pool, key, &values, limit, ts))
                    };
            }
            dims.push(dim);
        }
    }
    Ok(
        json!({"ref":r,"name":pool["name"],"provider":provider,"borrowMode":pool["borrowMode"],"lendingPercent":lend,"lendingUntil":a["lendingUntil"],"lendingActive":active,"policy":a["policy"],"weight":weight,"cap":cap,"accountVisible":visible,"dimensions":dims,"accounts":accounts}),
    )
}

fn schedule_block(db: &Connection, id: &str, reference: &str, ts: i64) -> Result<Option<Value>> {
    use schedules::Window;
    let closed = |reason: &str, label: Value, retry: Option<i64>| json!({"pool":reference,"state":"closed","reason":reason,"label":label,"retryAfterSeconds":retry,"reserves":[],"budget":null});
    Ok(match schedules::active(db, id, ts)? {
        Window::None => None,
        Window::Blackout(label) => Some(closed("blackout", label, None)),
        Window::Closed(retry) => Some(closed("outside-window", Value::Null, retry)),
        Window::Open(s) => {
            let budget = if let (Some(unit), Some(limit), Some(window)) = (
                s["budgetUnit"].as_str(),
                s["budgetValue"].as_f64(),
                s["budgetWindow"].as_str(),
            ) {
                let bucket = format!("{id}:sched:{}", s["id"].as_str().unwrap());
                let consumed = usage::consumed(db, &bucket, unit, window, ts)?
                    .values()
                    .sum::<f64>();
                json!({"unit":unit,"window":window,"exhausted":consumed>=limit})
            } else {
                Value::Null
            };
            let reserves = s["reserves"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| json!({"window":r["window"],"percent":r["percent"]}))
                .collect::<Vec<_>>();
            Some(
                json!({"pool":reference,"state":"open","reason":null,"label":s["label"],"retryAfterSeconds":null,"reserves":reserves,"budget":budget}),
            )
        }
    })
}
