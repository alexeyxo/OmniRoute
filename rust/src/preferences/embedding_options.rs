// Cache selectors use the OpenAI-compatible part of the embedding registry.
// Only display metadata is returned. Provider credentials never enter this query.
use super::*;
use rusqlite::Connection;
use std::sync::LazyLock;
static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/cache-embeddings.json")).unwrap()
});

fn text(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn merge(models: &mut Vec<Value>, rows: &[Value], synced: bool) {
    for row in rows {
        if synced && row["virtualModel"] == "antigravity-client-effort" {
            continue;
        }
        let Some(id) = text(&row["id"]).or_else(|| {
            if synced {
                text(&row["name"]).or_else(|| text(&row["model"]))
            } else {
                None
            }
        }) else {
            continue;
        };
        let index = models.iter().position(|m| m["rawId"] == id);
        if index.is_none()
            && row["modelType"] != "embedding"
            && row["apiFormat"] != "embeddings"
            && !row["supportedEndpoints"]
                .as_array()
                .is_some_and(|a| a.iter().any(|e| text(e) == Some("embeddings")))
        {
            continue;
        }
        let model = if let Some(i) = index {
            &mut models[i]
        } else {
            models.push(json!({"rawId":id,"name":id,"supportedInputTypes":["text"]}));
            models.last_mut().unwrap()
        };
        let name = text(&row["name"]).or_else(|| {
            if synced {
                text(&row["displayName"])
                    .or_else(|| text(&row["model"]))
                    .or(Some(id))
            } else {
                None
            }
        });
        if let Some(s) = name {
            model["name"] = json!(s);
        }
        for (source, dest) in [
            ("dimensions", "dimensions"),
            ("inputTokenLimit", "maxTokens"),
        ] {
            if row[source].as_f64().is_some_and(|n| n > 0.) {
                model[dest] = row[source].clone();
            }
        }
        if let Some(types) = row["supportedInputTypes"].as_array() {
            model["supportedInputTypes"] =
                json!(types.iter().filter(|v| v.is_string()).collect::<Vec<_>>());
        }
    }
}

pub(super) fn options(db: &Connection) -> Result<Value> {
    let mut connections = BTreeMap::new();
    let rows = native::rows(
        db,
        "SELECT provider,name,provider_specific_data FROM provider_connections ORDER BY is_active DESC,priority,id",
        [],
    )?;
    for row in rows {
        if let Some(id) = text(&row["provider"]) {
            connections.entry(id.to_owned()).or_insert(row);
        }
    }
    let registry = CATALOG["providers"].as_object().unwrap();
    let mut ids = registry
        .keys()
        .chain(connections.keys())
        .collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    let mut available = vec![];
    let mut synced = db.prepare(
        "SELECT value FROM key_value WHERE namespace='syncedAvailableModels' AND key LIKE ?",
    )?;
    let mut custom =
        db.prepare("SELECT value FROM key_value WHERE namespace='customModels' AND key=?")?;
    for id in ids {
        let canonical = CATALOG["aliases"][id].as_str().unwrap_or(id);
        if registry.get(canonical) == Some(&Value::Null) {
            continue;
        }
        let provider = &CATALOG["providers"][canonical];
        let connection = connections.get(id);
        let name = connection.and_then(|r| text(&r["name"])).unwrap_or(id);
        let mut result = json!({"id":id,"name":name,"hasConnection":connection.is_some()});
        let data = connection
            .map(|r| &r["providerSpecificData"])
            .map(|v| {
                v.as_str()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| v.clone())
            })
            .unwrap_or_default();
        if let Some(base) = text(&data["baseUrl"]).or_else(|| provider["baseUrl"].as_str()) {
            result["baseUrl"] = json!(base);
        }
        let mut models = provider["models"].as_array().cloned().unwrap_or_default();
        for (stmt, key, is_sync) in [
            (&mut synced, format!("{id}:%"), true),
            (&mut custom, id.clone(), false),
        ] {
            let mut records = stmt.query([key])?;
            while let Some(row) = records.next()? {
                if let Ok(rows) = serde_json::from_str::<Vec<Value>>(&row.get::<_, String>(0)?) {
                    merge(&mut models, &rows, is_sync);
                }
            }
        }
        for model in &mut models {
            model["id"] = json!(format!("{id}/{}", model["rawId"].as_str().unwrap()));
        }
        result["models"] = json!(models);
        available.push(result);
    }
    available.sort_by_cached_key(|v| {
        (
            v["hasConnection"] != true,
            v["name"].as_str().unwrap().to_lowercase(),
        )
    });
    Ok(json!({"providers":available}))
}

pub(super) async fn handle(State(app): State<App>) -> Response {
    match app.store.run(options).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}
