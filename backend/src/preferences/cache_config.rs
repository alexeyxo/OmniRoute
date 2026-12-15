use super::*;
use rusqlite::Connection;
pub(super) const MASK: &str = "********";
pub(super) const BASE: &str = "semanticCacheEmbeddingBaseUrl";
pub(super) const KEY: &str = "semanticCacheEmbeddingApiKey";
pub(super) const PROVIDER: &str = "semanticCacheEmbeddingProvider";
const DIMENSION: &str = "semanticCacheEmbeddingDimension";
const REDIS: &str = "semanticCacheRedisUrl";

fn invalid(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error":msg}))).into_response()
}
pub(super) fn validate(bytes: &[u8], probe: bool) -> Result<Value, Response> {
    let Ok(mut body) = serde_json::from_slice::<Value>(bytes) else {
        return Err(invalid("Invalid JSON body"));
    };
    if !body.is_object() {
        let message = validation::field(&json!({"type":"object"}), Some(&body)).unwrap_err();
        return Err(validation::invalid(vec![
            json!({"field":"","message":message}),
        ]));
    }
    let string = json!({"type":"string"});
    let boolean = json!({"type":"boolean"});
    let positive = json!({"type":"number","exclusiveMinimum":0});
    let required = json!({"type":"string","minLength":1});
    let fields = if probe {
        vec![
            ("provider", &required),
            ("model", &required),
            ("baseUrl", &string),
            ("apiKey", &string),
            ("dimensions", &positive),
        ]
    } else {
        vec![
            ("semanticCacheEnabled", &boolean),
            ("semanticCacheMaxSize", &positive),
            ("semanticCacheTTL", &positive),
            ("semanticCacheVectorEnabled", &boolean),
            ("semanticCacheBackend", &string),
            ("semanticCacheThreshold", &positive),
            (PROVIDER, &string),
            ("semanticCacheEmbeddingModel", &string),
            (DIMENSION, &positive),
            (BASE, &string),
            (KEY, &string),
            (REDIS, &string),
            ("semanticCacheRedisPrefix", &string),
            ("semanticCacheRequireZeroTemp", &boolean),
            ("promptCacheEnabled", &boolean),
            ("promptCacheStrategy", &string),
            ("alwaysPreserveClientCache", &string),
            ("idempotencyWindowMs", &positive),
            ("modelCatalogCacheTtlMs", &positive),
        ]
    };
    let mut errors = vec![];
    let mut output = json!({});
    for (name, default) in fields {
        let schema = match name {
            "semanticCacheBackend" => json!({"enum":["memory","redis"]}),
            "semanticCacheThreshold" => json!({"type":"number","minimum":0,"maximum":1}),
            "promptCacheStrategy" => json!({"enum":["auto","system-only","manual"]}),
            "alwaysPreserveClientCache" => json!({"enum":["auto","always","never"]}),
            _ => default.clone(),
        };
        if let Some(v) = body.get_mut(name) {
            if v.is_null() && matches!(name, KEY | REDIS | BASE | DIMENSION) {
                if matches!(name, KEY | REDIS) {
                    output[name] = json!("");
                }
                continue;
            }
            if schema["type"] == "string"
                && let Some(text) = v.as_str()
            {
                *v = json!(text.trim())
            }
        } else if !matches!(name, "provider" | "model") {
            continue;
        }
        match validation::field(&schema, body.get(name)) {
            Ok(v) => output[name] = v,
            Err(message) => errors.push(json!({"field":name,"message":message})),
        }
    }
    if !errors.is_empty() {
        return Err(validation::invalid(errors));
    }
    if let Some(s) = output[BASE].as_str().filter(|s| !s.is_empty())
        && embedding::endpoint(s).is_none()
    {
        return Err(invalid("Embedding endpoint is invalid or blocked"));
    }
    Ok(output)
}
fn flat(field: &str) -> bool {
    matches!(field, "idempotencyWindowMs" | "alwaysPreserveClientCache")
}
pub(super) fn read(db: &Connection) -> Result<Value> {
    let mut view = database::cache_defaults();
    view["idempotencyWindowMs"] = json!(5000);
    let flat_settings = dashboard::values(db, "settings")?;
    let stored = dashboard::values(db, "databaseSettings")?;
    for (field, v) in view.as_object_mut().unwrap() {
        let entry = if flat(field) {
            flat_settings.get(field)
        } else {
            stored
                .get(&format!("cache.{field}"))
                .or_else(|| stored.get("cache")?.get(field))
                .or_else(|| flat_settings.get(field))
        };
        if let Some(existing) = entry.filter(|x| !x.is_null()) {
            *v = existing.clone()
        }
    }
    Ok(view)
}
fn view(db: &Connection, secrets: &dashboard::Secrets) -> Result<Value> {
    let mut result = read(db)?;
    for field in [KEY, REDIS] {
        if let Some(value) = result[field].as_str().filter(|s| !s.is_empty()) {
            let redis = if field == REDIS {
                secrets.decode(value.to_owned()).ok().filter(|s| {
                    reqwest::Url::parse(s)
                        .is_ok_and(|url| url.username().is_empty() && url.password().is_none())
                })
            } else {
                None
            };
            result[field] = json!(redis.as_deref().unwrap_or(MASK));
        }
    }
    result["embeddingOptions"] = embedding_options::options(db)?["providers"].take();
    Ok(result)
}
pub(super) async fn handle(
    State(app): State<App>,
    method: Method,
    raw: axum::body::Bytes,
) -> Response {
    let secrets = app.shared.clone().unwrap();
    if method == Method::GET {
        return app
            .store
            .run(move |db| Ok(Json(view(db, &secrets)?).into_response()))
            .await
            .unwrap_or_else(internal);
    }
    let data = match validate(&raw, false) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let dir = app.server.as_ref().unwrap().data.clone();
    app.store
        .run(move |db| save(db, &dir, &secrets, data))
        .await
        .unwrap_or_else(internal)
}
fn save(
    db: &Connection,
    dir: &std::path::Path,
    secrets: &dashboard::Secrets,
    mut data: Value,
) -> Result<Response> {
    if data.as_object().unwrap().keys().any(|f| !flat(f))
        && let Err(e) = database::pre_write(db, dir)
    {
        eprintln!("Cache settings snapshot failed: {e}");
    }
    let tx = db.unchecked_transaction()?;
    let current = read(&tx)?;
    if [BASE, PROVIDER]
        .iter()
        .any(|f| data.get(*f).is_some_and(|v| *v != current[*f]))
        && current[KEY].as_str().is_some_and(|s| !s.is_empty())
        && (data.get(KEY).is_none() || data[KEY] == MASK)
    {
        return Ok(invalid(
            "CacheCredentialEndpointError: Re-enter or clear the embedding API key when changing its provider or endpoint",
        ));
    }
    for (name, v) in data.as_object_mut().unwrap() {
        let secret = matches!(name.as_str(), KEY | REDIS);
        if secret {
            if v == MASK {
                continue;
            }
            if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                *v = json!(secrets.encode(s)?);
            }
        }
        if !flat(name) {
            native::put(&tx, "databaseSettings", &format!("cache.{name}"), v)?;
        }
        if secret {
            tx.execute(
                "DELETE FROM key_value WHERE namespace='settings' AND key=?",
                [name.as_str()],
            )?;
        } else {
            native::put(&tx, "settings", name, v)?;
        }
    }
    tx.commit()?;
    Ok(Json(json!({"ok":true})).into_response())
}
