use super::*;

fn load(db: &Connection) -> Result<Value> {
    let raw = db
        .query_row(
            "SELECT value FROM tier_config WHERE key='tier_config'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let Some(mut v) = raw
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| validation::normalize("tierConfig", v).ok())
    else {
        return Ok(validation::tier_defaults());
    };
    let defaults = validation::tier_defaults();
    for key in ["providerOverrides", "modelOverrides", "freeProviders"] {
        if v.get(key).is_none() {
            v[key] = json!([])
        }
    }
    if v.get("version").is_none() {
        v["version"] = defaults["version"].clone()
    }
    for key in ["freeThreshold", "cheapThreshold"] {
        if v["defaults"].get(key).is_none() {
            v["defaults"][key] = defaults["defaults"][key].clone()
        }
    }
    Ok(v)
}
pub(super) async fn tier(State(app): State<App>, method: Method, body: Bytes) -> Response {
    let change = if method == Method::PUT {
        let v = serde_json::from_slice::<Value>(&body).unwrap_or_default();
        if !v["provider"].as_str().is_some_and(|s| !s.is_empty())
            || !matches!(v.get("tier"), Some(Value::Null))
                && !matches!(v["tier"].as_str(), Some("free" | "cheap" | "premium"))
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(relay::error_body(400, "Invalid tier override payload")),
            )
                .into_response();
        }
        Some(v)
    } else {
        None
    };
    app.store
        .run(move |db| tier_view(db, change))
        .await
        .unwrap_or_else(internal)
}
fn tier_view(db: &rusqlite::Connection, change: Option<Value>) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    let mut v = load(&tx)?;
    if let Some(change) = change {
        let list = v["providerOverrides"]
            .as_array_mut()
            .expect("validated overrides");
        let name = change["provider"].as_str().unwrap().to_lowercase();
        list.retain(|item| item["provider"].as_str().unwrap_or_default().to_lowercase() != name);
        if !change["tier"].is_null() {
            list.push(json!({"provider":change["provider"],"tier":change["tier"]}))
        }
        tx.execute("INSERT OR REPLACE INTO tier_config(key,value,updated_at) VALUES('tier_config',?,datetime('now'))",[v.to_string()])?;
    }
    tx.commit()?;
    Ok(Json(v).into_response())
}
pub(super) async fn metrics(State(app): State<App>) -> Response {
    app.store
        .run(discovery_metrics)
        .await
        .unwrap_or_else(internal)
}
fn discovery_metrics(db: &rusqlite::Connection) -> Result<Response> {
    let mut v = json!({"aliasRequests":0,"discoveryHits":0,"byModel":{}});
    let mut stmt=db.prepare("SELECT key, MAX(0, CAST(value AS INTEGER)) FROM key_value WHERE namespace='ccDiscoveryMetrics'")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key = row.get::<_, String>(0)?;
        let count = row.get::<_, Option<i64>>(1)?.unwrap_or_default();
        match key.as_str() {
            "req:total" => v["aliasRequests"] = count.into(),
            "discovery:hits" => v["discoveryHits"] = count.into(),
            k => {
                if let Some(name) = k.strip_prefix("req:model:") {
                    v["byModel"][name] = count.into()
                }
            }
        }
    }
    Ok(Json(v).into_response())
}

// Metrics are best-effort and must not prevent a model request.
pub(crate) async fn count_discovery(app: &App, alias: Option<&str>) {
    if app.server.is_none() {
        return;
    }
    let alias = alias.map(str::to_owned);
    let _ =
        app.store
            .run(move |db| {
                let tx = db.unchecked_transaction()?;
                let increment = |key: &str| {
                    tx.execute(
 "INSERT INTO key_value(namespace,key,value) VALUES('ccDiscoveryMetrics',?,'1')
  ON CONFLICT(namespace,key) DO UPDATE SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)",[key])
                };
                if let Some(model) = alias {
                    increment("req:total")?;
                    increment(&format!("req:model:{model}"))?;
                } else {
                    increment("discovery:hits")?;
                }
                tx.commit()?;
                Ok(())
            })
            .await;
}
