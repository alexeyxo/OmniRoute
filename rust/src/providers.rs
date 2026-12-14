mod deprecated;
pub(crate) mod inbox;
mod inventory;
pub(crate) mod models;
mod rankings;
use super::*;
use axum::{extract::Query, http::Method};
use rusqlite::params;
use std::collections::BTreeMap;
pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/free-models", get(inbox::list))
        .route(
            "/api/free-provider-rankings",
            get(rankings::list).options(rankings::options),
        )
        .route("/api/models/new", get(inbox::list))
        .route("/api/models/new/acknowledge", post(inbox::acknowledge))
        .route(
            "/api/providers/deprecated",
            get(deprecated::handle).post(deprecated::handle),
        )
        .route(
            "/api/provider-models",
            get(custom)
                .post(custom)
                .put(custom)
                .patch(custom)
                .delete(custom),
        )
        .route("/api/synced-available-models", get(custom))
        .route("/api/providers/{id}/models", get(probe))
        .route("/api/providers/{id}/test", post(probe))
        .route("/api/providers/{id}/sync-models", post(probe))
        .route("/api/providers/validate", post(probe))
        .route("/api/provider-nodes/validate", post(probe))
}

async fn custom(
    State(app): State<App>,
    uri: axum::http::Uri,
    method: Method,
    Query(q): Query<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    let data: Value = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return bad("Invalid model data"),
        }
    };
    let sync = uri.path() == "/api/synced-available-models";
    app.store
        .run(move |db| models::change(db, method, q, data, sync))
        .await
        .unwrap_or_else(internal)
}
pub async fn probe(
    State(app): State<App>,
    uri: axum::http::Uri,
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
    let path = uri.path();
    let started = std::time::Instant::now();
    let validate = path.ends_with("/validate");
    let sync = path.ends_with("/sync-models");
    let test = path.ends_with("/test");
    let provider = if validate {
        let id = data["provider"]
            .as_str()
            .unwrap_or("openai-compatible-test")
            .to_owned();
        let node = if path.contains("provider-nodes") {
            let Some(base) = data["baseUrl"].as_str() else {
                return bad("Missing baseUrl");
            };
            Some((
                "test".to_string(),
                base.to_owned(),
                data["type"]
                    .as_str()
                    .unwrap_or("openai-compatible")
                    .to_string(),
            ))
        } else {
            let p = id.clone();
            match app
                .store
                .run(move |db| {
                    use rusqlite::OptionalExtension;
                    Ok(db
                        .query_row(
                            "SELECT prefix,base_url,type FROM provider_nodes WHERE id=?",
                            [p],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()?)
                })
                .await
            {
                Ok(v) => v,
                Err(e) => return internal(e),
            }
        };
        match config::dashboard_provider(
            id,
            data["apiKey"].as_str().unwrap_or_default().to_owned(),
            node,
            vec![],
        ) {
            Ok(Some(p)) => p,
            _ => return bad("Unsupported provider"),
        }
    } else {
        let id = path.split('/').nth(3);
        let snapshot = match app.current().await {
            Ok(v) => v,
            Err(e) => return internal(e),
        };
        let Some(p) = snapshot
            .routes
            .providers
            .iter()
            .find(|p| p.connection.as_deref() == id)
        else {
            return admin::missing();
        };
        p.clone()
    };
    if provider.kiro_profile.is_some() {
        if test {
            let (client, _) = match egress::client(&app, &provider, "", None).await {
                Ok(c) => c,
                Err(e) => return internal(e),
            };
            let result = client
                .get(kiro::CREDITS)
                .header("authorization", provider.headers["authorization"].clone())
                .timeout(Duration::from_secs(15))
                .send()
                .await;
            let ok = result.is_ok_and(|r| r.status().is_success());
            let message = (!ok).then_some("Unable to check Kiro credits");
            if let Some(id)=provider.connection && let Err(e)=app.store.run(move|db|{
                db.execute("UPDATE provider_connections SET test_status=?,last_error=?,last_tested=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",params![if ok{"active"}else{"error"},message,id])?;Ok(())
            }).await{return internal(e)}
            return Json(json!({"valid":ok,"success":ok,"method":"credits","error":message}))
                .into_response();
        }
        let models = provider
            .models
            .keys()
            .map(|id| json!({"id":id,"name":id,"source":"registry"}))
            .collect::<Vec<_>>();
        return Json(json!({"ok":true,"provider":"kiro","models":models,"syncedModels":0,"source":"registry"})).into_response();
    }
    let refresh = uri.query().is_some_and(|s| {
        s.split('&').any(|field| {
            matches!(
                field,
                "refresh=true" | "preview=true" | "refresh=1" | "preview=1"
            )
        })
    });
    if !test
        && !sync
        && !validate
        && !refresh
        && (provider.id.starts_with("openai-compatible-")
            || provider.id.starts_with("anthropic-compatible-"))
    {
        let id = provider.id.clone();
        let connection = provider.connection.clone().unwrap_or_default();
        let cached=app.store.run(move|db|{
            let auto:bool=db.query_row("SELECT CASE WHEN json_valid(provider_specific_data) THEN coalesce(json_extract(provider_specific_data,'$.autoFetchModels'),0) ELSE 0 END FROM provider_connections WHERE id=?",[&connection],|r|r.get(0))?;
            if auto{return Ok(None)}
            let key=format!("{id}:{connection}");
            let models=dashboard::values(db,"syncedAvailableModels")?.remove(&key).unwrap_or(json!([]));
            let cached=models.as_array().is_some_and(|a|!a.is_empty());
            Ok(Some(json!({"provider":id,"connectionId":connection,"models":models,"source":if cached{"cache"}else{"local_catalog"},"intentional":true,"warning":if cached{"Auto-fetch disabled — using cached catalog"}else{"Auto-fetch disabled — no cached models available"}})))
        }).await;
        match cached {
            Ok(Some(v)) => return Json(v).into_response(),
            Err(e) => return internal(e),
            _ => {}
        }
    }
    let model_path = provider
        .models_path
        .as_deref()
        .unwrap_or("models")
        .trim_start_matches('/');
    let Ok(url) = reqwest::Url::parse(&format!("{}/{}", provider.base, model_path)) else {
        return bad("Invalid URL");
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return bad("Invalid URL");
    }
    let (client, _) = match egress::client(&app, &provider, "", None).await {
        Ok(pair) => pair,
        Err(e) => return internal(e),
    };
    let result = client
        .get(url)
        .headers(provider.headers)
        .timeout(Duration::from_secs(15))
        .send()
        .await;
    let ok = result.as_ref().is_ok_and(|r| r.status().is_success());
    let message = if ok {
        Value::Null
    } else if let Ok(r) = &result {
        json!(format!("Provider returned {}", r.status()))
    } else {
        json!("Unable to reach provider")
    };
    if test || validate {
        if let Some(id) = provider.connection {
            let msg = message.clone();
            if let Err(e)=app.store.run(move|db|{
                db.execute("UPDATE provider_connections SET test_status=?,last_error=?,last_tested=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",params![if ok{"active"}else{"error"},msg.as_str(),id])?;
                Ok(())
            }).await{return internal(e)}
        }
        if test {
            let status = result
                .as_ref()
                .ok()
                .filter(|r| !r.status().is_success())
                .map(|r| r.status().as_u16());
            return Json(json!({"valid":ok,"error":message,"warning":null,"refreshed":false,
              "diagnosis":{"type":if ok{"ok"}else if matches!(status,Some(401|403)){"auth"}else{"upstream"},"source":"upstream","message":message,"code":status},
              "latencyMs":started.elapsed().as_millis(),"statusCode":status,"runtime":null,"testedAt":chrono::Utc::now()})).into_response();
        }
        if path == "/api/provider-nodes/validate" {
            return Json(json!({"valid":ok,"error":message})).into_response();
        }
        return Json(json!({"valid":ok,"error":message,"warning":null,"method":"models_endpoint","capabilities":null,"providerSpecificData":null}))
            .into_response();
    }
    if !ok {
        return error(StatusCode::BAD_GATEWAY, message);
    }
    let response = result.unwrap();
    let Ok(payload) = response.json::<Value>().await else {
        return error(StatusCode::BAD_GATEWAY, "Invalid models response");
    };
    let Some(items) = payload["data"]
        .as_array()
        .or_else(|| payload["models"].as_array())
    else {
        return error(StatusCode::BAD_GATEWAY, "No models list");
    };
    let models: Vec<_> = items
        .iter()
        .filter_map(|m| {
            let id = m["id"]
                .as_str()
                .or_else(|| m["name"].as_str())
                .or_else(|| m.as_str())?;
            Some(json!({"id":id,"name":m["name"].as_str().unwrap_or(id),"source":"sync"}))
        })
        .collect();
    let id = provider.id;
    let connection = provider.connection.unwrap_or_default();
    if sync {
        let items = items.clone();
        let free = data["importFreeOnly"] == true;
        return app
            .store
            .run(move |db| {
                Ok(Json(inventory::sync(db, &id, &connection, &items, free)?).into_response())
            })
            .await
            .unwrap_or_else(internal);
    }
    Json(json!({"provider":id,"connectionId":connection,"models":models,"source":"api"}))
        .into_response()
}

pub async fn media(
    State(app): State<App>,
    uri: axum::http::Uri,
    policy: Option<axum::Extension<keys::Policy>>,
) -> Response {
    let (kind, endpoint) =
        if uri.path().ends_with("/embeddings") || uri.path().ends_with("/multimodal-embeddings") {
            ("embedding", "embeddings")
        } else if uri.path().ends_with("/images/generations") {
            ("image", "images")
        } else if uri.path().ends_with("/videos/generations") {
            ("video", "videos")
        } else {
            ("music", "music")
        };
    let snapshot = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    app.store
        .run(move |db| {
            let lists: Value = serde_json::from_str(include_str!("../model-lists.json"))?;
            let now = chrono::Utc::now().timestamp();
            let mut data = vec![];
            let mut seen = std::collections::HashSet::new();
            let mut add = |id: &str, provider: &str, m: &Value| {
                if let Some(p) = &policy
                    && (!p.allows(id)
                        || p.provider.as_ref().is_some_and(|name| name != provider)
                        || (!p.connections.is_empty()
                            && !snapshot.routes.providers.iter().any(|item| {
                                item.id == provider
                                    && item
                                        .connection
                                        .as_ref()
                                        .is_some_and(|c| p.connections.contains(c))
                            })))
                {
                    return;
                }
                if !seen.insert(id.to_string()) {
                    return;
                }
                let mut item =
                    json!({"id":id,"object":"model","created":now,"owned_by":provider,"type":kind});
                match kind {
                    "embedding" => item["dimensions"] = m["dimensions"].clone(),
                    "image" => item["supported_sizes"] = m["supportedSizes"].clone(),
                    _ => (),
                }
                data.push(item)
            };
            for m in lists[kind].as_array().unwrap() {
                add(
                    m["id"].as_str().unwrap(),
                    m["provider"].as_str().unwrap(),
                    m,
                );
            }
            for (provider, models) in dashboard::values(db, "customModels")? {
                for m in models.as_array().into_iter().flatten() {
                    if let Some(id) = m["id"].as_str()
                        && m["isHidden"] != true
                        && m["supportedEndpoints"]
                            .as_array()
                            .is_some_and(|l| l.iter().any(|x| x == endpoint))
                    {
                        add(&format!("{provider}/{id}"), &provider, m);
                    }
                }
            }
            Ok(Json(json!({"object":"list","data":data})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
