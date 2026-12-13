use super::*;
use crate::routing::Combo;
use axum::extract::FromRequest;
use axum::{
    extract::{Path, Query},
    http::Method,
};
use rusqlite::{Connection, params, types::ValueRef};
use std::collections::BTreeMap;
use uuid::Uuid;

type Params = BTreeMap<String, String>;
pub fn router() -> Router<App> {
    Router::new()
        .route("/api/usage/history", get(usage))
        .route("/api/combos", get(combos).post(change_combo))
        .route(
            "/api/combos/{id}",
            get(combo).put(change_combo).delete(change_combo),
        )
        .route("/api/combos/reorder", post(change_combo))
        .route("/api/providers", get(records).post(connections::write))
        .route(
            "/api/providers/{id}",
            get(records)
                .put(connections::write)
                .delete(connections::write),
        )
        .route("/api/provider-nodes", get(records).post(connections::node))
        .route(
            "/api/provider-nodes/{id}",
            axum::routing::put(connections::node).delete(connections::node),
        )
        .route(
            "/api/models/alias",
            get(records).put(records).delete(records),
        )
        .route("/api/memory", get(records).post(records))
        .route("/api/memory/{id}", get(records).delete(records))
        .route("/api/model-combo-mappings", get(records).post(records))
        .route(
            "/api/model-combo-mappings/{id}",
            get(records).delete(records).put(records),
        )
        .route("/api/webhooks", get(records).post(records))
        .route(
            "/api/webhooks/{id}",
            get(records).delete(records).put(records),
        )
}
pub fn missing() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error":"Not found"}))).into_response()
}
async fn usage(State(app): State<App>) -> Response {
    if app.server.is_some() {
        return reports::history(app).await;
    }
    if app.shared.is_some() {
        return unsupported();
    }
    match app.store.usage().await {
        Ok(rows) => Json(json!({"history":rows})).into_response(),
        Err(e) => internal(e),
    }
}
async fn list(app: &App) -> Result<Vec<Value>> {
    if app.shared.is_some() {
        return app.store.run(dashboard::combo_rows).await;
    }
    Ok(app
        .snapshot
        .read()
        .await
        .combos
        .iter()
        .map(|c| json!(c))
        .collect())
}
async fn combos(State(app): State<App>) -> Response {
    match list(&app).await {
        Ok(rows) => Json(json!({"combos":rows})).into_response(),
        Err(e) => internal(e),
    }
}
async fn combo(State(app): State<App>, Path(id): Path<String>) -> Response {
    match list(&app).await {
        Ok(rows) => rows
            .into_iter()
            .find(|v| v["id"] == id)
            .map(|v| Json(v).into_response())
            .unwrap_or_else(missing),
        Err(e) => internal(e),
    }
}

fn edit(
    combos: &mut Vec<Combo>,
    id: &str,
    method: &Method,
    mut patch: Value,
) -> Result<(StatusCode, Value)> {
    let mut status = StatusCode::OK;
    if id == "reorder" && *method == Method::POST {
        let ids = patch["comboIds"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Missing comboIds"))?;
        combos.sort_by_key(|c| ids.iter().position(|i| *i == c.id).unwrap_or(ids.len()));
        for (i, c) in combos.iter_mut().enumerate() {
            c.extra.insert("sortOrder".into(), json!(i + 1));
        }
        return Ok((status, json!({"combos":combos})));
    }
    let result = if *method == Method::POST {
        ensure!(patch.is_object(), "Expected combo");
        patch["id"] = Uuid::new_v4().to_string().into();
        let c: Combo = serde_json::from_value(patch)?;
        status = StatusCode::CREATED;
        combos.push(c.clone());
        json!(c)
    } else {
        let Some(i) = combos.iter().position(|c| c.id == id) else {
            return Ok((StatusCode::NOT_FOUND, json!({"error":"Combo not found"})));
        };
        if *method == Method::DELETE {
            combos.remove(i);
            json!({"success":true})
        } else {
            let mut value = json!(combos[i]);
            ensure!(patch.is_object(), "Expected combo");
            for field in [
                "name",
                "strategy",
                "models",
                "config",
                "isActive",
                "isHidden",
                "context_length",
            ] {
                if let Some(v) = patch.get(field) {
                    value[field] = v.clone()
                }
            }
            combos[i] = serde_json::from_value(value.clone())?;
            value
        }
    };
    Ok((status, result))
}
async fn change_combo(State(app): State<App>, req: Request) -> Response {
    let id = req.uri().path().rsplit('/').next().unwrap().to_owned();
    let method = req.method().clone();
    let patch = if method == Method::DELETE {
        Value::Null
    } else {
        match Json::<Value>::from_request(req, &()).await {
            Ok(Json(v)) => v,
            Err(e) => return bad(e),
        }
    };
    if app.server.is_some() && method != Method::DELETE && id != "reorder" {
        let mut options = json!({"name":"check","models":[]});
        if let Some(fields) = patch.as_object() {
            options.as_object_mut().unwrap().extend(fields.clone())
        }
        if !serde_json::from_value::<Combo>(options).is_ok_and(|c| c.models.len() <= 64) {
            return bad("Invalid model entries or unsupported combo strategy");
        }
    }
    if app.shared.is_some() {
        return app
            .store
            .run(move |db| dashboard::write_combo(db, &id, &method, patch))
            .await
            .unwrap_or_else(internal);
    }
    let mut snapshot = app.snapshot.write().await;
    let mut combos = snapshot.combos.clone();
    let (status, body) = match edit(&mut combos, &id, &method, patch) {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    if let Err(e) = snapshot.routes.validate(&combos) {
        return bad(e);
    }
    if let Err(e) = app.store.save(&combos).await {
        return internal(e);
    }
    Arc::make_mut(&mut snapshot).combos = combos;
    (status, Json(body)).into_response()
}

pub fn row_value(row: &rusqlite::Row, raw: bool) -> rusqlite::Result<Value> {
    let mut result = json!({});
    for (i, col) in row.as_ref().column_names().iter().enumerate() {
        if matches!(
            *col,
            "api_key" | "access_token" | "refresh_token" | "id_token"
        ) {
            continue;
        }
        let key = if raw {
            col.to_string()
        } else if *col == "quota_window_thresholds_json" {
            "quotaWindowThresholds".to_string()
        } else if *col == "rate_limit_overrides_json" {
            "rateLimitOverrides".to_string()
        } else {
            let mut name = String::new();
            let mut upper = false;
            for c in col.chars() {
                if c == '_' {
                    upper = true;
                    continue;
                }
                name.push(if upper { c.to_ascii_uppercase() } else { c });
                upper = false;
            }
            name
        };
        let value = match row.get_ref(i)? {
            ValueRef::Text(text) => {
                let s = String::from_utf8_lossy(text);
                if matches!(
                    *col,
                    "provider_specific_data"
                        | "metadata"
                        | "events"
                        | "rate_limit_overrides_json"
                        | "quota_window_thresholds_json"
                ) {
                    serde_json::from_str(&s).unwrap_or(Value::Null)
                } else {
                    json!(s)
                }
            }
            ValueRef::Integer(i)
                if matches!(*col, "is_active" | "rate_limit_protection" | "enabled") =>
            {
                json!(i == 1)
            }
            ValueRef::Integer(i) => json!(i),
            ValueRef::Real(n) => json!(n),
            _ if raw || *col == "expires_at" => Value::Null,
            _ => continue,
        };
        result[key] = value;
    }
    Ok(result)
}
async fn records(State(app): State<App>, Query(params): Query<Params>, req: Request) -> Response {
    if app.shared.is_none() {
        let s = app.snapshot.read().await;
        return match req.uri().path(){
            "/api/providers"=>Json(json!({"connections":s.routes.providers.iter().map(|p|json!({"provider":p.id,"id":p.id,"name":p.alias,"isActive":true})).collect::<Vec<_>>()})).into_response(),
            "/api/models/alias"=>Json(json!({"aliases":s.routes.aliases})).into_response(),
            _=>unsupported()
        };
    }
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    let input = if matches!(method, Method::POST | Method::PUT) {
        match Json::<Value>::from_request(req, &()).await {
            Ok(Json(v)) if v.is_object() => v,
            _ => return bad("Expected a JSON object"),
        }
    } else {
        Value::Null
    };
    match app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let response = manage(&tx, &path, method, params, input)?;
            if response.status().is_success() {
                tx.commit()?
            }
            Ok(response)
        })
        .await
    {
        Ok(v) => v,
        Err(e) => internal(e),
    }
}
fn manage(
    db: &Connection,
    path: &str,
    method: Method,
    q: Params,
    input: Value,
) -> Result<Response> {
    if path == "/api/models/alias" && method != Method::GET {
        if method == Method::DELETE {
            let Some(name) = q.get("alias") else {
                return Ok(bad("Alias required"));
            };
            db.execute(
                "DELETE FROM key_value WHERE namespace='modelAliases' AND key=?",
                [name],
            )?;
            return Ok(Json(json!({"success":true})).into_response());
        }
        let (Some(alias), Some(model)) = (input["alias"].as_str(), input["model"].as_str()) else {
            return Ok(bad("Alias and model required"));
        };
        db.execute(
            "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('modelAliases',?,?)",
            params![alias, json!(model).to_string()],
        )?;
        return Ok(Json(json!({"success":true,"model":model,"alias":alias})).into_response());
    }
    let mut parts = path.trim_start_matches("/api/").split('/');
    let resource = parts.next().unwrap();
    let mut id = parts.next().map(String::from);
    let raw = resource == "webhooks";
    let (sql, single, multiple) = match resource {
        "providers" => (
            "SELECT * FROM provider_connections WHERE (?1 IS NULL OR id=?1) ORDER BY priority,updated_at DESC",
            "connection",
            "connections",
        ),
        "provider-nodes" => (
            "SELECT * FROM provider_nodes WHERE ?1 IS NULL",
            "node",
            "nodes",
        ),
        "models" => {
            return Ok(
                Json(json!({"aliases":dashboard::values(db,"modelAliases")?})).into_response(),
            );
        }
        "webhooks" => (
            "SELECT * FROM webhooks WHERE (?1 IS NULL OR id=?1) ORDER BY created_at DESC",
            "webhook",
            "webhooks",
        ),
        "model-combo-mappings" => (
            "SELECT m.*,c.name AS combo_name FROM model_combo_mappings m LEFT JOIN combos c ON c.id=m.combo_id WHERE (?1 IS NULL OR m.id=?1) ORDER BY m.priority DESC,m.created_at",
            "mapping",
            "mappings",
        ),
        "memory" => (
            "SELECT * FROM memories WHERE (?1 IS NULL OR id=?1) AND (?2 IS NULL OR api_key_id=?2) AND (?3 IS NULL OR session_id=?3) AND (?4 IS NULL OR type=?4) ORDER BY created_at DESC LIMIT ?5 OFFSET ?6",
            "memory",
            "memories",
        ),
        _ => return Ok(unsupported()),
    };
    if method == Method::DELETE
        && let Some(id) = id
    {
        let statement = match resource {
            "memory" => "DELETE FROM memories WHERE id=?",
            "webhooks" => "DELETE FROM webhooks WHERE id=?",
            "model-combo-mappings" => "DELETE FROM model_combo_mappings WHERE id=?",
            _ => return Ok(unsupported()),
        };
        return Ok(if db.execute(statement, [id])? == 0 {
            missing()
        } else {
            Json(json!({"success":true})).into_response()
        });
    }
    let mut status = StatusCode::OK;
    if (method == Method::POST && id.is_none()) || (method == Method::PUT && id.is_some()) {
        let create = id.is_none();
        let key = id.get_or_insert_with(|| Uuid::new_v4().to_string()).clone();
        if create {
            status = StatusCode::CREATED
        }
        let now: String = db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?;
        let mut data = if create {
            json!({})
        } else {
            let Some(old) = db
                .prepare(sql)?
                .query_map([&key], |r| row_value(r, raw))?
                .next()
                .transpose()?
            else {
                return Ok(missing());
            };
            old
        };
        data.as_object_mut()
            .unwrap()
            .extend(input.as_object().unwrap().clone());
        let string = |k: &str| data[k].as_str().unwrap_or_default();
        let description = string("description");
        let enabled = data["enabled"].as_bool().unwrap_or(true);
        if description.len() > 1000 {
            return Ok(bad("Description too long"));
        }
        match resource {
            "memory" if create => {
                let kind = data["type"].as_str().unwrap_or("factual");
                if !matches!(kind, "factual" | "semantic" | "episodic" | "procedural")
                    || string("content").is_empty()
                    || string("key").is_empty()
                {
                    return Ok(bad("Invalid memory"));
                }
                data["id"] = json!(key);
                for (name, default) in [
                    ("type", json!("factual")),
                    ("metadata", json!({})),
                    ("apiKeyId", json!("")),
                    ("sessionId", json!("")),
                    ("expiresAt", Value::Null),
                ] {
                    if data.get(name).is_none() {
                        data[name] = default
                    }
                }
                data["createdAt"] = json!(now);
                data["updatedAt"] = json!(now);
                db.execute("INSERT INTO memories(id,api_key_id,session_id,type,key,content,metadata,created_at,updated_at,expires_at) VALUES(?,?,?,?,?,?,?,?,?,?)",params![key,data["apiKeyId"].as_str().unwrap_or_default(),data["sessionId"].as_str(),data["type"].as_str(),data["key"].as_str(),data["content"].as_str(),data["metadata"].to_string(),now,now,data["expiresAt"].as_str()])?;
                return Ok(Json(json!({"success":true,"id":data})).into_response());
            }
            "model-combo-mappings" => {
                let pattern = string("pattern").trim();
                let combo = string("comboId");
                if pattern.is_empty()
                    || pattern.len() > 500
                    || !db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM combos WHERE id=?)",
                        [combo],
                        |r| r.get::<_, bool>(0),
                    )?
                {
                    return Ok(bad("Invalid pattern or comboId"));
                }
                db.execute("INSERT INTO model_combo_mappings(id,pattern,combo_id,priority,enabled,description,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET pattern=excluded.pattern,combo_id=excluded.combo_id,priority=excluded.priority,enabled=excluded.enabled,description=excluded.description,updated_at=excluded.updated_at",params![key,pattern,combo,data["priority"].as_i64().unwrap_or_default(),enabled,description,now,now])?;
            }
            "webhooks" => {
                let url = string("url");
                let events = data.get("events").cloned().unwrap_or(json!(["*"]));
                if !reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
                    || url.len() > 2000
                    || string("secret").len() > 500
                    || !events
                        .as_array()
                        .is_some_and(|a| a.iter().all(Value::is_string))
                {
                    return Ok(bad("Invalid webhook"));
                }
                let secret = if create && string("secret").is_empty() {
                    Some(format!("whsec_{}", hex::encode(rand::random::<[u8; 24]>())))
                } else {
                    data["secret"].as_str().map(String::from)
                };
                db.execute("INSERT INTO webhooks(id,url,events,secret,description,enabled) VALUES(?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET url=excluded.url,events=excluded.events,secret=excluded.secret,description=excluded.description,enabled=excluded.enabled",params![key,url,events.to_string(),secret,description,enabled])?;
            }
            _ => return Ok(unsupported()),
        }
    } else if method != Method::GET {
        return Ok(unsupported());
    }
    let mut stmt = db.prepare(sql)?;
    let mut rows = if resource == "memory" {
        let limit = q
            .get("limit")
            .and_then(|s| s.parse::<u32>().ok())
            .map(i64::from)
            .unwrap_or(-1);
        let offset = q
            .get("offset")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        stmt.query_map(
            params![
                id,
                q.get("apiKeyId"),
                q.get("sessionId"),
                q.get("type"),
                limit,
                offset
            ],
            |r| row_value(r, false),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map([&id], |r| row_value(r, raw))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if id.is_some() {
        return Ok(if let Some(row) = rows.pop() {
            (status, Json(json!({(single):row}))).into_response()
        } else {
            missing()
        });
    }
    let mut result = json!({});
    if raw {
        for row in &mut rows {
            if let Some(s) = row["secret"].as_str() {
                row["secret"] = json!(format!("{}...", s.chars().take(10).collect::<String>()))
            }
        }
    }
    if resource == "memory" {
        let mut counts = BTreeMap::new();
        for row in &rows {
            *counts
                .entry(row["type"].as_str().unwrap_or_default())
                .or_insert(0) += 1
        }
        result["stats"] = json!({"total":rows.len(),"byType":counts});
    }
    if resource == "provider-nodes" {
        result["ccCompatibleProviderEnabled"] =
            json!(env::var("ENABLE_CC_COMPATIBLE_PROVIDER").as_deref() == Ok("true"))
    }
    result[multiple] = rows.into();
    Ok(Json(result).into_response())
}
