use super::*;
use axum::{extract::Query, http::Method};
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, sync::LazyLock};

pub(crate) static PUBLIC: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("../schema/public-catalog.json")).unwrap());
fn price_models(db: &Connection) -> Result<Value> {
    let mut catalog = PUBLIC["catalog"].clone();
    let nodes = native::rows(
        db,
        "SELECT id,name,prefix FROM provider_nodes ORDER BY id",
        [],
    )?;
    let mut prefixes = BTreeMap::new();
    for node in &nodes {
        if let Some(prefix) = node["prefix"]
            .as_str()
            .filter(|s| !s.is_empty() && catalog.get(s).is_none())
        {
            prefixes
                .entry(prefix)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(node));
        }
    }
    let mut add = |provider: &str, models: &Value, source: &str| {
        let pricing = source == "pricing";
        let id = if pricing {
            prefixes
                .get(provider)
                .and_then(|v| *v)
                .and_then(|v| v["id"].as_str())
                .unwrap_or(provider)
        } else {
            provider
        };
        let alias = if pricing {
            id
        } else {
            PUBLIC["aliases"][id].as_str().unwrap_or(id)
        };
        if catalog.get(alias).is_none() {
            let name = nodes
                .iter()
                .find(|v| v["id"] == id)
                .and_then(|v| v["name"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let mut c = id.chars();
                    c.next()
                        .map(|ch| ch.to_uppercase().to_string() + c.as_str())
                        .unwrap_or_default()
                });
            catalog[alias] = json!({"id":id,"alias":alias,"name":name,"authType":"unknown","format":"openai","models":[]});
            if let Some(node) = nodes.iter().find(|v| v["id"] == id) {
                let prefix = node["prefix"].as_str().unwrap_or_default();
                let eligible = prefixes.get(prefix).is_some_and(Option::is_some);
                catalog[alias]["modelOverrideEligible"] = eligible.into();
                if eligible {
                    catalog[alias]["displayPrefix"] = json!(prefix);
                }
            }
        }
        if pricing && id != provider {
            catalog[alias]["pricingKey"] = json!(provider);
        }
        let entries = catalog[alias]["models"].as_array_mut().unwrap();
        let mut insert = |key: &str, name: &str| {
            let item = json!({"id":key,"name":name,"custom":true});
            if let Some(old) = entries.iter_mut().find(|v| v["id"] == key) {
                if source == "customModels" {
                    *old = item
                }
            } else {
                entries.push(item);
            }
        };
        if let Some(list) = models.as_array() {
            for row in list {
                if let Some(key) = row["id"].as_str() {
                    insert(
                        key,
                        row["name"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(key),
                    );
                }
            }
        } else if let Some(map) = models.as_object() {
            for key in map.keys() {
                insert(key, key);
            }
        }
    };
    for source in ["syncedAvailableModels", "customModels"] {
        for (provider, models) in dashboard::values(db, source)? {
            add(provider.split(':').next().unwrap(), &models, source)
        }
    }
    for (provider, models) in prices(db)?.as_object().unwrap() {
        add(provider, models, "pricing")
    }
    for v in catalog.as_object_mut().unwrap().values_mut() {
        v["modelCount"] = json!(v["models"].as_array().unwrap().len());
    }
    Ok(catalog)
}
static DEFAULTS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("../assets/pricing.json")).unwrap());
pub(crate) fn prices(db: &Connection) -> Result<Value> {
    let mut out = DEFAULTS.clone();
    for namespace in ["pricing_synced", "models_dev_pricing", "pricing"] {
        for (provider, models) in dashboard::values(db, namespace)? {
            if let Value::Object(ms) = models {
                for (id, m) in ms {
                    if let (Some(existing), Some(overrides)) =
                        (out[&provider][&id].as_object_mut(), m.as_object())
                    {
                        existing.extend(overrides.clone());
                    } else {
                        out[&provider][id] = m;
                    }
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
    Ok(rates(db, provider, model)?.map(|(a, b)| (a * input as f64 + b * output as f64) / 1e6))
}
fn rates(db: &Connection, provider: &str, model: &str) -> Result<Option<(f64, f64)>> {
    // Look up just this model on the request path, even with a large synced catalog.
    let mut stmt=db.prepare_cached("SELECT m.value FROM key_value k, json_each(k.value) m
        WHERE k.key=? AND m.key=? AND k.namespace IN ('pricing','models_dev_pricing','pricing_synced')
        ORDER BY CASE k.namespace WHEN 'pricing' THEN 3 WHEN 'models_dev_pricing' THEN 2 ELSE 1 END")?;
    let mut rows = stmt.query(params![provider, model])?;
    let mut input = None;
    let mut output = None;
    let mut known = false;
    let mut apply = |rate: &Value| {
        if rate.is_object() {
            known = true;
            input = rate["input"].as_f64().or(input);
            output = rate["output"].as_f64().or(output);
        }
    };
    apply(&DEFAULTS[provider][model]);
    while let Some(row) = rows.next()? {
        apply(&serde_json::from_str(row.get_ref(0)?.as_str()?)?);
    }
    Ok(known.then_some((input.unwrap_or_default(), output.unwrap_or_default())))
}
#[derive(Default)]
pub(crate) struct Charge {
    pub amount: f64,
    pub rates: Option<(f64, f64)>,
}
pub(crate) fn charge(
    db: &Connection,
    key: Option<&str>,
    provider: &str,
    model: &str,
    input: u64,
    output: u64,
) -> Result<Charge> {
    let rates = rates(db, provider, model)?;
    let price = rates.map(|(a, b)| (a * input as f64 + b * output as f64) / 1e6);
    let cost = price.unwrap_or_default();
    if let Some(key) = key {
        if price.is_none() && (input > 0 || output > 0) {
            budget::unpriced(db, key)?;
        }
        db.execute("INSERT INTO domain_cost_history(api_key_id,cost,timestamp) VALUES(?,?,unixepoch('subsec')*1000)",params![key,cost])?;
    }
    Ok(Charge {
        amount: cost,
        rates,
    })
}
mod budget;
pub(crate) use budget::{Denial, blocked, flat_rate, reset_all};
pub(crate) use budget::{summary, token_window};
pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/pricing", get(handle).patch(handle).delete(handle))
        .route("/api/pricing/defaults", get(handle))
        .route("/api/pricing/models", get(handle))
        .route(
            "/api/usage/budget",
            get(budget::handle).post(budget::handle),
        )
        .route("/api/usage/budget/bulk", get(budget::bulk))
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
    let provider = field("provider");
    let model = field("model");
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let tx = db.unchecked_transaction()?;
        let result = match uri.path() {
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
            "/api/pricing/models" => price_models(&tx)?,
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
                if method == Method::PATCH {
                    json!(custom)
                } else {
                    prices(&tx)?
                }
            }
        };
        tx.commit()?;
        Ok(Json(result).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}
