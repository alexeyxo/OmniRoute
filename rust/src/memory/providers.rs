// Static metadata is generated from the TypeScript registries at build preparation.
// Connection state and local catalogs are resolved per request, without network calls.
use super::*;
use axum::http::{HeaderMap, Uri};
use std::{collections::HashSet, sync::LazyLock};
static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/memory-providers.json")).unwrap()
});

pub(super) async fn handle(State(app): State<App>, headers: HeaderMap, uri: Uri) -> Response {
    let Some(secrets) = app.shared.clone() else {
        return unsupported();
    };
    if app.server.is_some() && !auth::valid(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Unauthorized"})),
        )
            .into_response();
    }
    let kind = if uri.path().ends_with("rerank-providers") {
        "rerank"
    } else {
        "embeddings"
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let result = listings(&tx, &secrets, kind)?;
            tx.commit()?;
            Ok(Json(json!({"providers":result})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

fn listings(db: &Connection, secrets: &Secrets, kind: &str) -> Result<Vec<Value>> {
    let mut configured = HashSet::new();
    let mut active = HashSet::new();
    let mut query=db.prepare("SELECT provider,id,api_key,access_token,
   (rate_limited_until IS NULL OR rate_limited_until='' OR
    coalesce(unixepoch(rate_limited_until)*1000,cast(rate_limited_until as integer))<=unixepoch()*1000)
   FROM provider_connections WHERE is_active=1")?;
    let mut rows = query.query([])?;
    while let Some(r) = rows.next()? {
        let provider = r.get::<_, String>(0)?;
        let id = r.get::<_, String>(1)?;
        active.insert(format!("{provider}:{id}"));
        if r.get::<_, bool>(4)?
            && [2, 3].into_iter().any(|i| {
                r.get::<_, String>(i)
                    .ok()
                    .and_then(|s| secrets.decode(s).ok())
                    .is_some_and(|s| !s.is_empty())
            })
        {
            configured.insert(provider);
        }
    }
    let mut result = CATALOG[kind].as_array().unwrap().clone();
    let mut seen = HashSet::new();
    for item in &mut result {
        let id = item["provider"].as_str().unwrap().to_owned();
        item["hasKey"] = json!(configured.contains(&id));
        seen.insert(id);
    }
    let mut models = BTreeMap::<String, Vec<Value>>::new();
    let mut kv=db.prepare("SELECT namespace,key,value FROM key_value WHERE namespace IN ('syncedAvailableModels','customModels')
    ORDER BY namespace DESC,key")?;
    let mut source = kv.query([])?;
    while let Some(row) = source.next()? {
        let key = row.get::<_, String>(1)?;
        let synced = row.get::<_, String>(0)? == "syncedAvailableModels";
        let node = if synced {
            if !active.contains(&key) {
                continue;
            }
            key.rsplit_once(':').unwrap().0
        } else {
            &key
        };
        if let Ok(rows) = serde_json::from_str::<Vec<Value>>(&row.get::<_, String>(2)?) {
            models.entry(node.into()).or_default().extend(rows)
        }
    }
    for node in native::rows(
        db,
        "SELECT id,prefix,base_url,api_type FROM provider_nodes ORDER BY id",
        [],
    )? {
        let Some(prefix) = node["prefix"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains(['/', ' ']))
        else {
            continue;
        };
        if node["baseUrl"].as_str().is_none_or(str::is_empty) || seen.contains(prefix) {
            continue;
        }
        let api = node["apiType"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let rows = models
            .remove(node["id"].as_str().unwrap_or_default())
            .unwrap_or_default();
        let items = typed_models(rows, &api, kind, prefix);
        if items.is_empty() && api != kind && !matches!(api.as_str(), "chat" | "responses") {
            continue;
        }
        seen.insert(prefix.to_owned());
        result.push(json!({"provider":prefix,"hasKey":true,"models":items}));
    }
    if kind == "embeddings" {
        for id in CATALOG["fallback"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
        {
            if configured.contains(id) && seen.insert(id.to_owned()) {
                result.push(json!({"provider":id,"hasKey":true,"models":[]}));
            }
        }
    }
    Ok(result)
}
fn typed_models(rows: Vec<Value>, api: &str, kind: &str, prefix: &str) -> Vec<Value> {
    // A manual type override wins over a discovered model without changing its position.
    let mut order = vec![];
    let mut models = BTreeMap::new();
    for row in &rows {
        let Some(id) = row["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let entry = models.entry(id).or_insert_with(|| {
            order.push(id);
            (id, api == kind)
        });
        if let Some(name) = row["name"].as_str().filter(|s| !s.is_empty()) {
            entry.0 = name
        }
        if let Some(endpoints) = row["supportedEndpoints"].as_array() {
            entry.1 = endpoints.iter().any(|e| e == kind)
        }
    }
    order
        .into_iter()
        .filter_map(|id| {
            let (name, include) = models[id];
            include.then(|| json!({"id":format!("{prefix}/{id}"),"name":name,"dimensions":null}))
        })
        .collect()
}
#[test]
fn manual_endpoint_overrides_preserve_order_and_names() {
    let rows = vec![
        json!({"id":"a","name":"A"}),
        json!({"id":"b","supportedEndpoints":["rerank"]}),
        json!({"id":"a","supportedEndpoints":["rerank"]}),
        json!({"id":"b","name":"B"}),
    ];
    assert_eq!(
        typed_models(rows.clone(), "embeddings", "rerank", "local"),
        vec![
            json!({"id":"local/a","name":"A","dimensions":null}),
            json!({"id":"local/b","name":"B","dimensions":null})
        ]
    );
    assert!(typed_models(rows, "embeddings", "embeddings", "local").is_empty());
}
