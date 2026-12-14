pub(crate) mod discovery;
pub(crate) mod filters;
pub(crate) mod openrouter_stats;
pub(crate) mod overrides;
use super::*;
use axum::extract::Query;
use rusqlite::params;
use std::collections::BTreeMap;

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/model-capability-overrides",
            get(overrides::handle)
                .patch(overrides::handle)
                .delete(overrides::handle),
        )
        .route(
            "/api/providers/openrouter-stats",
            get(openrouter_stats::handle),
        )
        .route("/api/models/openrouter-catalog", get(catalog))
        .route("/api/skills/marketplace", get(catalog))
        .route("/api/skills/install", post(install))
        .route("/api/skills/marketplace/install", post(install))
        .route("/api/version-manager/status", get(versions))
        .route(
            "/api/settings/lkgp-cache",
            axum::routing::delete(invalidate),
        )
}
async fn versions(State(app): State<App>) -> Response {
    let query = "SELECT id,tool,current_version,installed_version,pinned_version,binary_path,status,pid,port,auto_update,auto_start,last_health_check,last_update_check,health_status,error_message,created_at,updated_at FROM version_manager";
    app.store
        .run(move |db| {
            let mut tools = native::rows(db, query, [])?;
            for tool in &mut tools {
                for field in ["autoStart", "autoUpdate"] {
                    tool[field] = json!(tool[field] == 1 || tool[field] == true);
                }
                for field in [
                    "currentVersion",
                    "installedVersion",
                    "pinnedVersion",
                    "pid",
                    "lastHealthCheck",
                    "lastUpdateCheck",
                    "errorMessage",
                    "binaryPath",
                ] {
                    tool.as_object_mut()
                        .unwrap()
                        .entry(field)
                        .or_insert(Value::Null);
                }
            }
            Ok(Json(tools).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
async fn invalidate(State(app): State<App>) -> Response {
    app.store
        .run(|db| {
            db.execute("DELETE FROM key_value WHERE namespace='lkgp'", [])?;
            Ok(Json(json!({"cleared":true})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
async fn install(
    State(app): State<App>,
    uri: axum::http::Uri,
    Json(data): Json<Value>,
) -> Response {
    let market = uri.path().contains("marketplace");
    let action = move |db: &rusqlite::Connection| -> Result<Response> {
        if market
            && dashboard::values(db, "settings")?
                .get("skillsProvider")
                .and_then(Value::as_str)
                != Some("skillsmp")
        {
            return Ok((StatusCode::CONFLICT,Json(json!({"error":"Active skills provider is not SkillsMP. Switch provider in Settings → Memory & Skills."}))).into_response());
        }
        let Some(name) = data["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 100)
        else {
            return Ok(bad("Invalid name"));
        };
        let version = data["version"].as_str().unwrap_or("1.0.0");
        if version.split('.').count() != 3 || !version.split('.').all(|s| s.parse::<u32>().is_ok())
        {
            return Ok(bad("Expected a semantic version"));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let Some(handler) = data[if market {
            "skillMdContent"
        } else {
            "handlerCode"
        }]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 50000) else {
            return Ok(bad("Invalid skill content"));
        };
        let schema = if market {
            json!({"input":{"content":"string"},"output":{"result":"string"}})
        } else {
            data["schema"].clone()
        };
        if !schema.is_object() {
            return Ok(bad("Expected a skill schema"));
        }
        let owner = if market {
            "skillsmp"
        } else {
            data["apiKeyId"].as_str().unwrap_or("system")
        };
        // These handlers are stored as data. The Rust process does not evaluate user JavaScript.
        db.execute("INSERT INTO skills(id,api_key_id,name,version,description,schema,handler,enabled) VALUES(?,?,?,?,?,?,?,1)",params![id,owner,name,version,data["description"].as_str(),schema.to_string(),handler])?;
        Ok(Json(json!({"success":true,"id":id})).into_response())
    };
    app.store.run(action).await.unwrap_or_else(internal)
}
pub(crate) fn popular_skills(
    db: &rusqlite::Connection,
) -> Result<(&'static str, [&'static str; 5])> {
    Ok(
        if dashboard::values(db, "settings")?
            .get("skillsProvider")
            .and_then(Value::as_str)
            == Some("skillsmp")
        {
            (
                "skillsmp",
                [
                    "web-search",
                    "file-reader",
                    "sql-assistant",
                    "devops-helper",
                    "docs-assistant",
                ],
            )
        } else {
            (
                "skillssh",
                ["git", "terminal", "postgres", "kubernetes", "playwright"],
            )
        },
    )
}
async fn catalog(
    State(app): State<App>,
    uri: axum::http::Uri,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let market = uri.path().ends_with("/marketplace");
    if market && q.get("q").is_none_or(|s| s.trim().is_empty()) {
        return app.store.run(|db|{
            let (_,names)=popular_skills(db)?;
            let skills=names.map(|name|json!({"name":name,"description":format!("Popular skill: {name}"),"installCount":0}));
            Ok(Json(json!({"skills":skills})).into_response())
        }).await.unwrap_or_else(internal);
    }
    let refresh = q.get("refresh").is_some_and(|s| s == "true");
    let config = app
        .store
        .run(move |db| {
            if market {
                Ok(dashboard::values(db, "settings")?.remove("skillsmpApiKey"))
            } else {
                Ok(dashboard::values(db, "nativeCatalog")?.remove("openrouter"))
            }
        })
        .await;
    let cached = match config {
        Ok(v) => v.unwrap_or_default(),
        Err(e) => return internal(e),
    };
    let now = routing::timestamp();
    let req = if market {
        let Some(key) = cached.as_str().filter(|k| !k.is_empty()) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"SkillsMP API key not configured. Add it in Settings → AI."})),
            )
                .into_response();
        };
        app.client
            .get(crate::endpoint("https://skillsmp.com/api/v1/skills/search"))
            .query(&[("q", q.get("q").map_or("", String::as_str))])
            .bearer_auth(key)
    } else {
        if cached["time"].as_u64().is_some_and(|t| t + 3600 > now) && !refresh {
            return Json(catalog_view(&cached, "cache")).into_response();
        }
        // Optional operator-provided mirror of the public catalog. Never attach credentials.
        let url = env::var("OMNIROUTE_OPENROUTER_CATALOG_URL")
            .unwrap_or_else(|_| "https://openrouter.ai/api/v1/models".into());
        app.client.get(url)
    };
    let fetched = match req.timeout(Duration::from_secs(15)).send().await {
        Ok(res) if res.status().is_success() => res.json::<Value>().await.ok(),
        _ => None,
    };
    if market {
        return match fetched {
            Some(v) => Json(json!({"skills":v["skills"]})).into_response(),
            None => error(StatusCode::BAD_GATEWAY, "Marketplace request failed"),
        };
    }
    let Some(payload) = fetched.filter(|v| v["data"].is_array()) else {
        if cached.is_object() {
            return Json(catalog_view(&cached, "stale-cache")).into_response();
        }
        return error(StatusCode::BAD_GATEWAY, "Catalog unavailable");
    };
    let data = json!({"data":payload["data"],"time":now,"cachedAt":chrono::Utc::now()});
    app.store
        .run(move |db| {
            native::put(db, "nativeCatalog", "openrouter", &data)?;
            let mut response = catalog_view(&data, "fresh");
            if refresh {
                response["meta"].as_object_mut().unwrap().remove("stale");
            }
            Ok(Json(response).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
fn catalog_view(item: &Value, source: &str) -> Value {
    let mut meta = json!({"source":source,"stale":source=="stale-cache","count":item["data"].as_array().map(Vec::len)});
    if source != "fresh" && item["cachedAt"].is_string() {
        meta["cachedAt"] = item["cachedAt"].clone();
    }
    json!({"object":"list","data":item["data"],"meta":meta})
}

pub(super) static SNAPSHOT: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../catalog.json")).expect("model picker catalog")
});

pub(super) fn provider_id(id: &str) -> &str {
    SNAPSHOT["catalog"]
        .get(id)
        .and_then(|entry| entry["id"].as_str())
        .unwrap_or(id)
}

pub(crate) fn versioned(mut body: Value, version: String) -> Response {
    body["catalogVersion"] = json!(version);
    ([("x-model-catalog-version", version)], Json(body)).into_response()
}

// /api/models/catalog is grouped for the model picker. /api/models stays flat.
pub(super) async fn grouped(State(app): State<App>) -> Response {
    use std::collections::HashSet;
    app.store.run(|db|{
        let mut stmt=db.prepare("SELECT DISTINCT provider FROM provider_connections")?;
        let providers=stmt.query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
        let mut groups=SNAPSHOT["catalog"].as_object().unwrap().clone();
        for group in groups.values_mut(){
            let id=group.as_object_mut().unwrap().remove("id").unwrap_or_default();
            group["active"]=json!(id.as_str().is_some_and(|s|providers.contains(s)));
        }
        for (id,models) in dashboard::values(db,"customModels")? {
            let alias=SNAPSHOT["aliases"][&id].as_str().unwrap_or(&id);
            let group=groups.entry(alias.to_string()).or_insert_with(||json!({
                "provider":SNAPSHOT["names"][&id].as_str().unwrap_or(alias),
                "active":providers.contains(&id),"models":[]
            }));
            let entries=group["models"].as_array_mut().unwrap();
            let mut seen:HashSet<String>=entries.iter().filter_map(|m|m["id"].as_str().map(str::to_owned)).collect();
            for model in models.as_array().into_iter().flatten(){
                let Some(name)=model["id"].as_str() else{continue};
                let full=format!("{alias}/{name}");
                if seen.insert(full.clone()){
                    entries.push(json!({"id":full,"name":model["name"].as_str().filter(|s|!s.is_empty()).unwrap_or(name),"type":"chat","custom":model["source"]!="imported"}));
                }
            }
        }
        Ok(versioned(json!({"catalog":groups}),price_sync::catalog_version(db)?))
    }).await.unwrap_or_else(internal)
}
