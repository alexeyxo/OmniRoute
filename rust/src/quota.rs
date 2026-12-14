// Management API for quota sharing. All related writes share the SQLite transaction.
use super::*;
use axum::{
    extract::{Path, Query},
    http::{HeaderMap, Method, Uri},
    routing::patch,
};
use chrono::{SecondsFormat, Utc};
use native::rows;
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use uuid::Uuid;

pub(crate) mod availability;
mod combos;
mod enforce;
mod history;
pub(crate) mod key;
mod self_view;
pub(crate) mod tokens;
mod usage;
pub(crate) use enforce::record;
mod pools;
mod schedules;
mod validate;
type QueryMap = BTreeMap<String, String>;
static SPEC: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../schema/quota.json")).expect("quota schema")
});

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/v1/me/quota/{provider}",
            get(self_view::handle).patch(self_view::handle),
        )
        .route("/api/providers/quota-windows", get(availability::handle))
        .route(
            "/api/usage/key-quota",
            get(key::handle).post(key::handle).delete(key::handle),
        )
        .route(
            "/api/usage/token-limits",
            get(tokens::handle)
                .post(tokens::handle)
                .delete(tokens::handle),
        )
        .route("/api/usage/availability", get(availability::handle))
        .route("/api/settings/banked-reset-auto/history", get(handle))
        .route("/api/quota/groups", get(handle).post(handle))
        .route("/api/quota/groups/{id}", patch(handle).delete(handle))
        .route("/api/quota/plans", get(handle))
        .route(
            "/api/quota/plans/{id}",
            get(handle).put(handle).delete(handle),
        )
        .route("/api/quota/pools", get(handle).post(handle))
        .route(
            "/api/quota/pools/{id}",
            get(handle).patch(handle).delete(handle),
        )
        .route("/api/quota/preview", get(handle))
        .route("/api/quota/pools/{id}/usage", get(handle))
        .route("/api/quota/pools/{id}/log", get(handle))
        .route("/api/quota/pools/{id}/schedules", get(handle).put(handle))
        .route("/api/quota/keys/{id}/models", get(handle))
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn ok(v: Value) -> Response {
    Json(v).into_response()
}
fn empty() -> Response {
    StatusCode::NO_CONTENT.into_response()
}
fn reject(status: u16, message: &str) -> Response {
    let code = match status {
        400 => "bad_request",
        404 => "model_not_found",
        500 => "internal_server_error",
        _ => "",
    };
    let kind = if status >= 500 {
        "server_error"
    } else {
        "invalid_request_error"
    };
    (
        StatusCode::from_u16(status).unwrap(),
        Json(json!({"error":{"message":message,"type":kind,"code":code}})),
    )
        .into_response()
}
fn array(text: &Value) -> Value {
    text.as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_array)
        .unwrap_or(json!([]))
}
fn strings(db: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<String>> {
    Ok(db
        .prepare(sql)?
        .query_map(args, |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}
struct RequestData {
    method: Method,
    id: String,
    query: QueryMap,
    body: Value,
    request_id: Option<String>,
}
impl RequestData {
    fn audit(&self, db: &Connection, action: &str, id: &str, metadata: Value) -> Result<()> {
        db.execute("INSERT INTO native_quota_audit(created,action,target,metadata,request_id) VALUES(?,?,?,?,?)",params![now(),action,id,metadata.to_string(),self.request_id])?;
        Ok(())
    }
}
async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    method: Method,
    Path(params): Path<QueryMap>,
    Query(query): Query<QueryMap>,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let request_id = headers
        .get("x-request-id")
        .and_then(|s| s.to_str().ok())
        .map(str::to_string);
    let id = params.get("id").cloned().unwrap_or_default();
    let body = serde_json::from_slice(&bytes).unwrap_or_default();
    let mut req = RequestData {
        method,
        id,
        query,
        body,
        request_id,
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let section = uri.path().split('/').nth(3).unwrap_or_default();
            let sub = uri.path().split('/').nth(5).unwrap_or_default();
            let schema = match (section, sub, &req.method) {
                ("groups", _, &Method::POST | &Method::PATCH) => Some("GroupCreate"),
                ("plans", _, &Method::PUT) => Some("PlanUpsert"),
                ("pools", "", &Method::POST) => Some("PoolCreate"),
                ("pools", "", &Method::PATCH) => Some("PoolUpdate"),
                _ => None,
            };
            if let Some(schema) = schema {
                req.body = match validate::body(schema, &req.body) {
                    Ok(v) => v,
                    Err(e) => return Ok(reject(400, &e)),
                };
            }
            let response = match (section, sub) {
                ("banked-reset-auto", _) => history::read(&tx, &req.query)?,
                ("plans", _) => plans(&tx, &req)?,
                ("groups", _) => groups(&tx, &req)?,
                ("pools", "schedules") => schedules::handle(&tx, &req)?,
                ("preview", _) => enforce::preview(&tx, &req)?,
                ("pools", "usage") => usage::handle(&tx, &req.id)?,
                ("pools", "log") => pools::log(&tx, &req)?,
                ("keys", "models") => combos::models(&tx, &req.id)?,
                _ => pools::handle(&tx, &req)?,
            };
            if response.status().is_success() {
                tx.commit()?
            }
            Ok(response)
        })
        .await
        .unwrap_or_else(internal)
}
fn groups(db: &Connection, r: &RequestData) -> Result<Response> {
    let id = &r.id;
    let name = r.body["name"].as_str();
    match r.method {
        Method::GET => Ok(ok(
            json!({"groups":rows(db,"SELECT id,name,created_at FROM quota_groups ORDER BY created_at",[])?}),
        )),
        Method::POST => {
            let id = Uuid::new_v4().to_string();
            let created = now();
            db.execute(
                "INSERT INTO quota_groups(id,name,created_at) VALUES(?,?,?)",
                params![id, name, created],
            )?;
            Ok((
                StatusCode::CREATED,
                Json(json!({"group":{"id":id,"name":name,"createdAt":created}})),
            )
                .into_response())
        }
        Method::DELETE => {
            if id == "group-demo" {
                return Ok(reject(
                    409,
                    "Cannot delete the protected seed group 'group-demo'. Reassign its pools to another group first.",
                ));
            }
            if db.query_row(
                "SELECT EXISTS(SELECT 1 FROM quota_pools WHERE group_id=?)",
                [id],
                |row| row.get::<_, bool>(0),
            )? {
                return Ok(reject(
                    409,
                    &format!("Group '{id}' has pools; reassign or delete them first."),
                ));
            }
            if db.execute("DELETE FROM quota_groups WHERE id=?", [id])? == 0 {
                return Ok(reject(404, "Group not found"));
            }
            Ok(empty())
        }
        _ => {
            let pools = strings(
                db,
                "SELECT id FROM quota_pools WHERE group_id=? ORDER BY created_at",
                [id],
            )?;
            for pool in &pools {
                combos::remove(db, pool)?
            }
            if db.execute(
                "UPDATE quota_groups SET name=? WHERE id=?",
                params![name, id],
            )? == 0
            {
                return Ok(reject(404, "Group not found"));
            }
            for pool in pools {
                combos::sync(db, &pool)?
            }
            Ok(ok(
                json!({"group":rows(db,"SELECT id,name,created_at FROM quota_groups WHERE id=?",[id])?.pop()}),
            ))
        }
    }
}
fn catalog() -> Vec<Value> {
    let mut entries = SPEC["plans"].as_array().unwrap().clone();
    for p in &mut entries {
        p["connectionId"] = Value::Null;
        p["source"] = json!("auto")
    }
    entries
}
fn manual(db: &Connection, id: Option<&str>) -> Result<Vec<Value>> {
    let mut entries = rows(
        db,
        "SELECT connection_id,provider,dimensions_json,source FROM provider_plans WHERE ?1 IS NULL OR connection_id=?1 ORDER BY provider",
        [id],
    )?;
    for p in &mut entries {
        p["dimensions"] = array(&p["dimensionsJson"]);
        p.as_object_mut().unwrap().remove("dimensionsJson");
    }
    Ok(entries)
}
fn provider(db: &Connection, id: &str) -> Result<String> {
    Ok(db
        .query_row(
            "SELECT provider FROM provider_connections WHERE id=?",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_else(|| "unknown".into()))
}
fn resolve(db: &Connection, id: &str, provider: &str) -> Result<Value> {
    if let Some(p) = manual(db, Some(id))?
        .pop()
        .filter(|p| p["dimensions"].as_array().is_some_and(|d| !d.is_empty()))
    {
        return Ok(p);
    }
    Ok(catalog()
        .into_iter()
        .find(|p| p["provider"] == provider)
        .unwrap_or_else(
            || json!({"connectionId":null,"provider":provider,"dimensions":[],"source":"manual"}),
        ))
}
fn plans(db: &Connection, r: &RequestData) -> Result<Response> {
    let id = &r.id;
    if id.is_empty() {
        let mut list = catalog();
        for p in manual(db, None)? {
            if let Some(entry) = list.iter_mut().find(|v| v["provider"] == p["provider"]) {
                *entry = p
            } else {
                list.push(p)
            }
        }
        return Ok(ok(json!({"plans":list})));
    }
    let provider = provider(db, id)?;
    if r.method == Method::DELETE {
        let old = manual(db, Some(id))?.pop();
        db.execute("DELETE FROM provider_plans WHERE connection_id=?", [id])?;
        let provider = old
            .as_ref()
            .and_then(|v| v["provider"].as_str())
            .unwrap_or(&provider);
        r.audit(
            db,
            "quota.plan.updated",
            id,
            json!({"provider":provider,"source":"auto","reverted":true}),
        )?;
        return Ok(empty());
    }
    if r.method == Method::PUT {
        let dimensions = &r.body["dimensions"];
        db.execute("INSERT INTO provider_plans(connection_id,provider,dimensions_json,source,updated_at) VALUES(?,?,?,'manual',?)
          ON CONFLICT(connection_id) DO UPDATE SET provider=excluded.provider,dimensions_json=excluded.dimensions_json,source='manual',updated_at=excluded.updated_at",params![id,provider,dimensions.to_string(),now()])?;
        r.audit(
            db,
            "quota.plan.updated",
            id,
            json!({"provider":provider,"dimensions":dimensions,"source":"manual"}),
        )?;
    }
    let plan = match manual(db, Some(id))?.pop() {
        Some(v) => v,
        None => resolve(db, id, &provider)?,
    };
    Ok(ok(json!({"plan":plan})))
}

#[derive(Clone, Default)]
pub(crate) struct Access {
    pub models: Option<Vec<String>>,
    pub allocated: bool,
}
pub(crate) fn access(db: &Connection, v: &Value, connections: &mut Vec<String>) -> Result<Access> {
    if v.get("allowedQuotas").is_none() {
        return Ok(Access::default());
    }
    let key = v["id"].as_str().unwrap();
    let allocated = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM quota_allocations WHERE api_key_id=?)",
        [key],
        |r| r.get(0),
    )?;
    let mut models = None;
    if v["allowedQuotas"].as_array().is_some_and(|a| !a.is_empty()) {
        let (mut names, scope) = combos::scope(db, key)?;
        if connections.is_empty() {
            *connections = scope
        } else {
            connections.retain(|id| scope.contains(id))
        }
        if connections.is_empty() {
            names.clear()
        }
        models = Some(names)
    }
    Ok(Access { models, allocated })
}
pub(crate) async fn filter(
    app: &App,
    s: &Snapshot,
    key: String,
    targets: &mut Vec<routing::Target>,
) -> Result<Option<Response>> {
    let candidates = targets
        .iter()
        .map(|t| {
            let p = &s.routes.providers[t.index];
            (p.connection.clone(), p.id.clone(), t.model.clone())
        })
        .collect::<Vec<_>>();
    let decisions = app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let values = candidates
                .iter()
                .map(|(conn, provider, model)| match conn {
                    Some(c) => enforce::decide(&tx, &key, c, provider, Some(model)),
                    None => Ok(json!({"kind":"allow"})),
                })
                .collect::<Result<Vec<_>>>()?;
            tx.commit()?;
            Ok(values)
        })
        .await?;
    let mut selected = targets
        .drain(..)
        .zip(&decisions)
        .filter(|(_, d)| d["kind"] == "allow")
        .collect::<Vec<_>>();
    selected.sort_by_key(|(_, d)| d["deprioritize"] == true);
    targets.extend(selected.into_iter().map(|(t, _)| t));
    if targets.is_empty()
        && let Some(d) = decisions.first()
    {
        let mut response = error(
            StatusCode::TOO_MANY_REQUESTS,
            d["reason"].as_str().unwrap_or("Quota exceeded"),
        );
        if let Some(seconds) = d["retryAfterSeconds"].as_i64() {
            response
                .headers_mut()
                .insert("retry-after", HeaderValue::from(seconds));
        }
        return Ok(Some(response));
    }
    Ok(None)
}
