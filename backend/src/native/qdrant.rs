use super::*;
use axum::{body::Bytes, http::Uri};
use std::{collections::HashSet, sync::LazyLock, time::Duration};
mod remote;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/settings/qdrant", get(handle).put(handle))
        .route("/api/settings/qdrant/embedding-models", get(models))
        .route("/api/settings/qdrant/health", get(handle))
        .route("/api/settings/qdrant/search", post(handle))
        .route("/api/settings/qdrant/cleanup", post(handle))
}

struct Config {
    host: String,
    port: u16,
    collection: String,
    model: String,
    key: String,
    quantization: String,
    enabled: bool,
    days: i64,
}
impl Config {
    fn read(settings: &Map) -> Self {
        let text = |key: &str, env_key: &str, default: &str| {
            settings
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    env::var(env_key)
                        .ok()
                        .map(|v| v.trim().to_owned())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| default.into())
        };
        let port = settings
            .get("qdrantPort")
            .and_then(Value::as_f64)
            .or_else(|| text("qdrantPort", "QDRANT_PORT", "6333").parse().ok())
            .map(|v| v.round() as u16)
            .filter(|n| *n > 0)
            .unwrap_or(6333);
        Self {
            host: text("qdrantHost", "QDRANT_HOST", ""),
            port,
            collection: text("qdrantCollection", "QDRANT_COLLECTION", "omniroute_memory"),
            model: text(
                "qdrantEmbeddingModel",
                "QDRANT_EMBEDDING_MODEL",
                "openai/text-embedding-3-small",
            ),
            key: text("qdrantApiKey", "QDRANT_API_KEY", ""),
            quantization: settings
                .get("qdrantQuantization")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "int8" | "binary"))
                .unwrap_or("none")
                .into(),
            enabled: settings.get("qdrantEnabled") == Some(&Value::Bool(true)),
            days: settings
                .get("memoryRetentionDays")
                .and_then(Value::as_f64)
                .unwrap_or(30.)
                .round()
                .clamp(1., 365.) as i64,
        }
    }
    fn view(&self) -> Value {
        let masked = (!self.key.is_empty()).then(|| {
            let n = self.key.chars().count().saturating_sub(4);
            format!("***{}", self.key.chars().skip(n).collect::<String>())
        });
        json!({"enabled":self.enabled,"host":self.host,"port":self.port,"collection":self.collection,
        "embeddingModel":self.model,"quantization":self.quantization,"hasApiKey":masked.is_some(),"apiKeyMasked":masked})
    }
}

fn parse(raw: &[u8], search: bool) -> Result<Map, Box<Response>> {
    let invalid = |v: Value| Box::new((StatusCode::BAD_REQUEST, Json(v)).into_response());
    let data: Value = serde_json::from_slice(raw)
        .map_err(|_| invalid(json!({"error":{"message":"Invalid JSON body","details":[]}})))?;
    let fields = if search {
        vec![
            ("query", json!({"type":"string","minLength":1})),
            ("topK", json!({"type":"integer","minimum":1,"maximum":50})),
        ]
    } else {
        vec![
            ("enabled", json!({"type":"boolean"})),
            ("host", json!({"type":"string"})),
            (
                "port",
                json!({"type":"integer","minimum":1,"maximum":65535}),
            ),
            ("collection", json!({"type":"string","minLength":1})),
            ("embeddingModel", json!({"type":"string","minLength":1})),
            ("quantization", json!({"enum":["none","int8","binary"]})),
            ("apiKey", json!({"type":"string"})),
        ]
    };
    let mut errors = vec![];
    let mut updates = Map::new();
    if let Some(obj) = data.as_object() {
        for (field, schema) in &fields {
            if !obj.contains_key(*field) && *field != "query" {
                continue;
            }
            match validation::field(schema, obj.get(*field)) {
                Ok(value) if search => {
                    updates.insert(field.to_string(), value);
                }
                Ok(mut value) => {
                    if *field == "enabled" {
                        updates.insert(
                            "memoryVectorStore".into(),
                            json!(if value == true { "qdrant" } else { "auto" }),
                        );
                    }
                    if *field == "apiKey" && value == "" {
                        value = Value::Null;
                    }
                    let key = format!("qdrant{}{}", field[..1].to_uppercase(), &field[1..]);
                    updates.insert(key, value);
                }
                Err(message) => errors.push(json!({"field":field,"message":message})),
            }
        }
        let extra: Vec<_> = obj
            .keys()
            .filter(|k| !fields.iter().any(|(f, _)| k == f))
            .map(String::as_str)
            .collect();
        if !extra.is_empty() {
            let msg = format!(
                "Unrecognized key{}: {}",
                if extra.len() == 1 { "" } else { "s" },
                extra
                    .iter()
                    .map(|k| format!("\"{k}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            errors.push(json!({"field":"","message":msg,"keys":extra}));
        }
    } else if let Err(message) = validation::field(&json!({"type":"object"}), Some(&data)) {
        errors.push(json!({"field":"","message":message}));
    }
    if !errors.is_empty() {
        return Err(invalid(
            json!({"message":"Invalid request","details":errors}),
        ));
    }
    Ok(updates)
}

async fn handle(State(app): State<App>, uri: Uri, method: Method, body: Bytes) -> Response {
    let search = uri.path().ends_with("/search");
    let mut data = if method == Method::PUT || search {
        match parse(&body, search) {
            Ok(v) => v,
            Err(r) => return *r,
        }
    } else {
        Map::new()
    };
    let updates = (method == Method::PUT).then(|| std::mem::take(&mut data));
    let state = app.clone();
    let cfg = match app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let mut old = dashboard::values(&tx, "settings")?;
            if let Some(updates) = updates {
                settings_view::write(&tx, &state, &mut old, updates)?;
            }
            tx.commit()?;
            Ok(Config::read(&old))
        })
        .await
    {
        Ok(cfg) => cfg,
        Err(e) => return internal(e),
    };
    let result = match uri.path().rsplit('/').next() {
        Some("health") => cfg.health(&app.client).await,
        Some("cleanup") => cfg.cleanup(&app.client).await,
        Some("search") => {
            cfg.search(
                &app,
                data["query"].as_str().unwrap(),
                data.get("topK")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .min(20),
            )
            .await
        }
        _ => cfg.view(),
    };
    Json(result).into_response()
}

static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/qdrant-models.json")).unwrap()
});
async fn models(State(app): State<App>) -> Response {
    let Some(secrets) = app.shared.clone() else {
        return unsupported();
    };
    let result=app.store.run(move|db|{
        let mut configured=HashSet::new();
        let mut openrouter=None;
        let mut stmt=db.prepare("SELECT provider,auth_type,api_key FROM provider_connections WHERE is_active=1 ORDER BY priority")?;
        let mut rows=stmt.query([])?;
        while let Some(r)=rows.next()?{
            let id:String=r.get(0)?;
            let key=r.get::<_,Option<String>>(2)?.and_then(|s|secrets.decode(s).ok()).filter(|s|!s.trim().is_empty());
            if key.is_some() || r.get::<_,Option<String>>(1)?.as_deref()==Some("oauth") ||
                CATALOG["keyless"].as_array().unwrap().iter().any(|p|p==&id){
                if id=="openrouter" && openrouter.is_none(){openrouter=key;}
                configured.insert(id);
            }
        }
        Ok((configured,openrouter))
    }).await;
    let (configured, key) = match result {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let mut models: Vec<_> = CATALOG["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| {
            v["value"]
                .as_str()
                .and_then(|s| s.split_once('/'))
                .is_some_and(|(p, _)| configured.contains(p))
        })
        .cloned()
        .collect();
    if let Some(key) = key
        && let Ok(r) = app
            .client
            .get("https://openrouter.ai/api/v1/models?output_modalities=embeddings")
            .bearer_auth(key)
            .timeout(Duration::from_secs(7))
            .send()
            .await
        && r.status().is_success()
        && let Ok(data) = r.json::<Value>().await
        && let Some(rows) = data["data"].as_array()
    {
        for row in rows {
            let Some(id) = row["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let value = format!("openrouter/{id}");
            if models.iter().any(|m| m["value"] == value) {
                continue;
            }
            let name = row["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
            models.push(json!({"value":value,"label":format!("{value} - {name}")}));
        }
        models.sort_by_cached_key(|m| m["value"].as_str().unwrap().to_lowercase());
    }
    Json(json!({"models":models})).into_response()
}
