use super::*;
use axum::{extract::Query, http::Method};
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, sync::LazyLock};

static DEFAULTS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("../pricing.json")).unwrap());
pub(crate) fn prices(db: &Connection) -> Result<Value> {
    let mut out = DEFAULTS.clone();
    for namespace in ["pricing_synced", "models_dev_pricing", "pricing"] {
        for (provider, models) in dashboard::values(db, namespace)? {
            if let Value::Object(ms) = models {
                for (id, m) in ms {
                    out[&provider][id] = m;
                }
            }
        }
    }
    Ok(out)
}
pub(crate) fn estimate(
    db: &Connection,
    provider: &str,
    model: &str,
    input: u64,
    output: u64,
) -> Result<Option<f64>> {
    // Look up just this model on the request path, even with a large synced catalog.
    let rate:Value=db.query_row("SELECT coalesce((SELECT m.value FROM key_value k, json_each(k.value) m
        WHERE k.key=? AND m.key=? AND k.namespace IN ('pricing','models_dev_pricing','pricing_synced')
        ORDER BY CASE k.namespace WHEN 'pricing' THEN 1 WHEN 'models_dev_pricing' THEN 2 ELSE 3 END LIMIT 1),'null')",
        params![provider,model],|r|r.get::<_,String>(0)).map(|s|serde_json::from_str(&s))??;
    let rate = if rate.is_null() {
        &DEFAULTS[provider][model]
    } else {
        &rate
    };
    if !rate.is_object() {
        return Ok(None);
    }
    let cost = (rate["input"].as_f64().unwrap_or_default() * input as f64
        + rate["output"].as_f64().unwrap_or_default() * output as f64)
        / 1e6;
    Ok(Some(cost))
}
pub fn charge(
    db: &Connection,
    key: Option<&str>,
    provider: &str,
    model: &str,
    input: u64,
    output: u64,
) -> Result<f64> {
    let cost = estimate(db, provider, model, input, output)?.unwrap_or_default();
    if let Some(key) = key {
        db.execute("INSERT INTO domain_cost_history(api_key_id,cost,timestamp) VALUES(?,?,unixepoch('subsec')*1000)",params![key,cost])?;
    }
    Ok(cost)
}
pub fn summary(db: &Connection, id: &str) -> Result<Value> {
    let budget = native::rows(db, "SELECT * FROM domain_budgets WHERE api_key_id=?", [id])?
        .pop()
        .unwrap_or_default();
    let (day,month,n):(f64,f64,u64)=db.query_row("SELECT total(cost) FILTER(WHERE timestamp>=1000*unixepoch('now','start of day')),total(cost),count(*) FROM domain_cost_history WHERE api_key_id=? AND timestamp>=1000*unixepoch('now','start of month')",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    let daily = budget["dailyLimitUsd"].as_f64().unwrap_or_default();
    let monthly = budget["monthlyLimitUsd"].as_f64().unwrap_or_default();
    let allowed = (daily <= 0. || day < daily) && (monthly <= 0. || month < monthly);
    let warning = daily > 0. && day >= daily * budget["warningThreshold"].as_f64().unwrap_or(0.8);
    Ok(
        json!({"dailyTotal":day,"monthlyTotal":month,"totalEntries":n,"budget":budget,"budgetCheck":{"allowed":allowed,"dailyUsed":day,"dailyLimit":daily,"warningReached":warning}}),
    )
}
pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/pricing", get(handle).patch(handle).delete(handle))
        .route("/api/pricing/defaults", get(handle))
        .route("/api/pricing/models", get(handle))
        .route("/api/usage/budget", get(handle).post(handle))
        .route(
            "/api/fallback/chains",
            get(handle).post(handle).delete(handle),
        )
}
async fn handle(
    State(app): State<App>,
    method: Method,
    uri: axum::http::Uri,
    Query(q): Query<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    let data: Value = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return bad("Invalid JSON"),
        }
    };
    let field = |name: &str| {
        q.get(name)
            .cloned()
            .or_else(|| data[name].as_str().map(String::from))
    };
    let id = field("apiKeyId");
    let provider = field("provider");
    let model = field("model");
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let tx = db.unchecked_transaction()?;
        let result = match uri.path() {
            "/api/usage/budget" => {
                let Some(id) = id else {
                    return Ok((
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":"apiKeyId query param is required"})),
                    )
                        .into_response());
                };
                if method == Method::GET {
                    summary(&tx, &id)?
                } else {
                    let Some(daily) = data["dailyLimitUsd"].as_f64() else {
                        return Ok(bad("Missing daily limit"));
                    };
                    let monthly = data["monthlyLimitUsd"].as_f64().unwrap_or(0.);
                    let warning = data["warningThreshold"].as_f64().unwrap_or(0.8);
                    if daily < 0. || monthly < 0. || !(0.0..=1.0).contains(&warning) {
                        return Ok(bad("Invalid budget"));
                    }
                    tx.execute(
                        "INSERT OR REPLACE INTO domain_budgets VALUES(?,?,?,?)",
                        params![id, daily, monthly, warning],
                    )?;
                    json!({"success":true,"apiKeyId":id,"dailyLimitUsd":daily})
                }
            }
            "/api/fallback/chains" => {
                if method == Method::GET {
                    let mut v = json!({});
                    for row in native::rows(&tx, "SELECT * FROM domain_fallback_chains", [])? {
                        v[row["model"].as_str().unwrap()] =
                            serde_json::from_str(row["chain"].as_str().unwrap())?
                    }
                    v
                } else if let Some(model) = model {
                    if method == Method::DELETE {
                        let removed = tx
                            .execute("DELETE FROM domain_fallback_chains WHERE model=?", [model])?;
                        json!({"success":true,"removed":removed>0})
                    } else {
                        let Some(mut chain) = data["chain"].as_array().cloned() else {
                            return Ok(bad("Missing chain"));
                        };
                        if chain.len() > 32
                            || chain
                                .iter()
                                .any(|r| !r["provider"].as_str().is_some_and(config::valid_name))
                        {
                            return Ok(bad("Invalid chain"));
                        }
                        chain.sort_by_key(|r| r["priority"].as_i64().unwrap_or(0));
                        tx.execute("INSERT OR REPLACE INTO domain_fallback_chains(model,chain) VALUES(?,?)",params![model,json!(chain).to_string()])?;
                        json!({"success":true,"model":model})
                    }
                } else {
                    return Ok(bad("Missing model"));
                }
            }
            "/api/pricing/defaults" => DEFAULTS.clone(),
            "/api/pricing/models" => {
                let reg: Value = serde_json::from_str(include_str!("../registry.json"))?;
                let mut catalog = json!({});
                for (id, p) in reg.as_object().unwrap() {
                    let alias = p["alias"].as_str().unwrap_or(id);
                    let models = p["models"]
                        .as_object()
                        .unwrap()
                        .keys()
                        .map(|m| json!({"id":m,"name":m}))
                        .collect::<Vec<_>>();
                    catalog[alias] = json!({"id":id,"alias":alias,"name":id,"models":models});
                }
                catalog
            }
            _ => {
                let mut custom = dashboard::values(&tx, "pricing")?;
                if method == Method::PATCH {
                    let Some(map) = data.as_object() else {
                        return Ok(bad("Expected pricing"));
                    };
                    for (id, models) in map {
                        let Some(ms) = models.as_object() else {
                            return Ok(bad("Expected models"));
                        };
                        let old = custom.entry(id.clone()).or_insert(json!({}));
                        for (name, m) in ms {
                            if !m.as_object().is_some_and(|v| {
                                v.values().all(|n| n.as_f64().is_some_and(|f| f >= 0.))
                            }) {
                                return Ok(bad("Invalid price"));
                            }
                            old[name] = m.clone();
                        }
                        native::put(&tx, "pricing", id, old)?;
                    }
                } else if method == Method::DELETE {
                    if let (Some(p), Some(m)) = (&provider, &model) {
                        if let Some(v) = custom.get_mut(p)
                            && let Some(map) = v.as_object_mut()
                        {
                            map.remove(m);
                            native::put(&tx, "pricing", p, v)?;
                        }
                    } else if model.is_some() {
                        return Ok(bad("Missing provider"));
                    } else {
                        tx.execute("DELETE FROM key_value WHERE namespace='pricing' AND (?1 IS NULL OR key=?1)",[provider])?;
                    }
                }
                prices(&tx)?
            }
        };
        tx.commit()?;
        Ok(Json(result).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}
