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
// Keep the id (and execution history) when reinstalling a given version.
// Older Rust databases lack the unique index on (api_key_id, name, version).
pub(crate) fn save_skill(
    db: &rusqlite::Connection,
    data: &Value,
    owner: &str,
    version: &str,
    schema: &Value,
    handler: &str,
    source: Option<&str>,
) -> Result<String> {
    let tags = match source {
        Some("skillsmp") => json!(["popular", "marketplace"]),
        Some("skillssh") => json!(["popular", "community"]),
        _ => json!([]),
    };
    let name = data["name"].as_str().unwrap_or_default();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Ok(db.query_row(
    "INSERT INTO skills(id,api_key_id,name,version,description,schema,handler,enabled,mode,source_provider,tags,install_count,created_at,updated_at)
    VALUES(COALESCE((SELECT id FROM skills WHERE api_key_id=?1 AND name=?2 AND version=?3 ORDER BY rowid LIMIT 1),?4),?1,?2,?3,?5,?6,?7,1,?8,?9,?10,?11,?12,?12)
    ON CONFLICT(id) DO UPDATE SET description=excluded.description,schema=excluded.schema,handler=excluded.handler,
    enabled=1,mode=excluded.mode,source_provider=excluded.source_provider,tags=excluded.tags,install_count=excluded.install_count,updated_at=excluded.updated_at RETURNING id",
    params![owner,name,version,uuid::Uuid::new_v4().to_string(),data["description"].as_str(),schema.to_string(),handler,if source.is_some(){"auto"}else{"on"},source,tags.to_string(),i32::from(source.is_some()),now], |r|r.get(0))?)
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
        if market
            && (name.encode_utf16().count() > 64
                || !data["description"]
                    .as_str()
                    .is_some_and(|s| (1..=1024).contains(&s.encode_utf16().count())))
        {
            return Ok(bad("Invalid skill metadata"));
        }
        let owner = if market {
            "system"
        } else {
            data["apiKeyId"].as_str().unwrap_or("system")
        };
        let handler = if market {
            format!("// Installed from SkillsMP\n// SKILL.md content:\n{handler}")
        } else {
            handler.to_owned()
        };
        let id = save_skill(
            db,
            &data,
            owner,
            version,
            &schema,
            &handler,
            market.then_some("skillsmp"),
        )?;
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
    serde_json::from_str(include_str!("../assets/catalog.json")).expect("model picker catalog")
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

// Public, keyless defaults are generated from the offline reference, never operator data.
pub(super) fn defaults(s: &Snapshot) -> Vec<Value> {
    static MODELS: std::sync::LazyLock<Vec<Value>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../schema/default-models.json"))
            .expect("default model metadata")
    });
    let created = routing::timestamp();
    let blocked = s.settings.get("blockedProviders").and_then(Value::as_array);
    MODELS
        .iter()
        .filter(|m| {
            !blocked.is_some_and(|list| {
                list.iter().any(|blocked| {
                    let prefix = m["id"]
                        .as_str()
                        .unwrap_or_default()
                        .split('/')
                        .next()
                        .unwrap_or_default();
                    blocked == &m["owned_by"] || blocked == prefix
                })
            })
        })
        .map(|m| {
            let mut row = m.clone();
            row["created"] = json!(created);
            row
        })
        .collect()
}

// The picker groups the same public rows as /v1, including model capabilities.
// Never expose a disabled provider just because it appears in the static registry.
pub(super) async fn grouped(
    State(app): State<App>,
    policy: Option<axum::Extension<keys::Policy>>,
) -> Response {
    let s = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let mut groups = BTreeMap::<String, Value>::new();
    for row in model_rows(&s, policy.as_deref(), true) {
        let owner = row["owned_by"]
            .as_str()
            .filter(|id| !id.is_empty())
            .unwrap_or("unknown");
        let bucket=groups.entry(owner.to_owned()).or_insert_with(||json!({"provider":SNAPSHOT["names"][owner].as_str().unwrap_or(owner),"active":owner!="unknown","models":[]}));
        let name = ["name", "root", "id"]
            .iter()
            .find_map(|k| row[*k].as_str().filter(|s| !s.is_empty()));
        let mut entry = json!({"id":row["id"],"name":name,"type":row["type"].as_str().unwrap_or("chat"),"custom":row["custom"]==true});
        if row["free"] == true {
            entry["free"] = json!(true);
        }
        for k in [
            "subtype",
            "capabilities",
            "context_length",
            "max_output_tokens",
            "input_modalities",
            "output_modalities",
            "supported_endpoints",
        ] {
            if !row[k].is_null() {
                entry[k] = row[k].clone();
            }
        }
        bucket["models"].as_array_mut().unwrap().push(entry);
    }
    app.store
        .run(move |db| {
            Ok(versioned(
                json!({"catalog":groups}),
                price_sync::catalog_version(db)?,
            ))
        })
        .await
        .unwrap_or_else(internal)
}
