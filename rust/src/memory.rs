// Memory management for the dashboard. Only the documented fields are editable.
mod providers;
use super::*;
use axum::{
    body::Bytes,
    extract::{Path, Query},
    http::Method,
};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, time::Instant};
use uuid::Uuid;
type Filters = BTreeMap<String, String>;
const TYPES: [&str; 4] = ["factual", "episodic", "procedural", "semantic"];

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/memory", get(list).post(create))
        .route("/api/memory/{id}", get(one).put(one).delete(one))
        .route("/api/memory/health", get(health))
        .route("/api/memory/embedding-providers", get(providers::handle))
        .route("/api/memory/rerank-providers", get(providers::handle))
}
fn timestamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn date(v: &Value) -> Option<String> {
    if let Some(ms) = v.as_i64() {
        return DateTime::<Utc>::from_timestamp_millis(ms).map(timestamp);
    }
    let s = v.as_str()?.trim();
    [s.to_owned(), format!("{s}Z"), format!("{s}T00:00:00Z")]
        .iter()
        .find_map(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|dt| timestamp(dt.to_utc()))
}
fn invalid(details: Vec<Value>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"message":"Invalid request","details":details})),
    )
        .into_response()
}
fn validated(raw: &[u8], create: bool) -> Result<Value, Box<Response>> {
    let input: Value = serde_json::from_slice(raw).map_err(|_| {
        Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid JSON body","details":[]}})),
            )
                .into_response(),
        )
    })?;
    let mut out = if create {
        json!({"apiKeyId":"","sessionId":"","type":"factual","metadata":{},"expiresAt":null})
    } else {
        json!({})
    };
    let mut issues = vec![];
    let fields: &[&str] = if create {
        &[
            "content",
            "key",
            "type",
            "sessionId",
            "apiKeyId",
            "metadata",
            "expiresAt",
        ]
    } else {
        &["type", "key", "content", "metadata"]
    };
    if let Err(message) = validation::field(&json!({"type":"object"}), Some(&input)) {
        return Err(Box::new(invalid(vec![
            json!({"field":"","message":message}),
        ])));
    }
    for &name in fields {
        let value = input.get(name);
        if value.is_none() && (!create || !matches!(name, "content" | "key")) {
            continue;
        }
        let parsed = match name {
            "type" => validation::field(&json!({"enum":TYPES}), value),
            "key" | "content" => validation::field(&json!({"type":"string","minLength":1}), value),
            "metadata" => validation::field(&json!({"type":"object"}), value)
                .map_err(|e| e.replace("expected object", "expected record")),
            "expiresAt" if input[name].is_null() => Ok(Value::Null),
            "expiresAt" => date(&input[name])
                .map(Value::String)
                .ok_or_else(|| "Invalid input: expected date, received Date".into()),
            _ => validation::field(&json!({"type":"string"}), value),
        };
        match parsed {
            Ok(v) => out[name] = v,
            Err(message) => issues.push(json!({"field":name,"message":message})),
        }
    }
    if !create {
        let extras = input
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| !fields.contains(&k.as_str()))
            .collect::<Vec<_>>();
        if !extras.is_empty() {
            let suffix = if extras.len() == 1 { "" } else { "s" };
            let names = extras
                .iter()
                .map(|s| json!(s).to_string())
                .collect::<Vec<_>>()
                .join(", ");
            issues.push(json!({"field":"","message":format!("Unrecognized key{suffix}: {names}"),"keys":extras}));
        }
    }
    if issues.is_empty() {
        Ok(out)
    } else {
        Err(Box::new(invalid(issues)))
    }
}
pub(crate) fn view(mut v: Value) -> Value {
    for key in ["key", "sessionId"] {
        if !v[key].is_string() {
            v[key] = json!("");
        }
    }
    for k in ["createdAt", "updatedAt", "expiresAt", "lastAccessedAt"] {
        v[k] = json!(date(&v[k]));
    }
    if !v["metadata"].is_object() {
        v["metadata"] = json!({})
    }
    if !v["accessCount"].is_number() {
        v["accessCount"] = json!(0)
    }
    v.as_object_mut().unwrap().retain(|k, _| {
        matches!(
            k.as_str(),
            "id" | "apiKeyId"
                | "sessionId"
                | "key"
                | "content"
                | "type"
                | "metadata"
                | "createdAt"
                | "updatedAt"
                | "expiresAt"
                | "accessCount"
                | "lastAccessedAt"
        )
    });
    v
}
fn find(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(native::rows(db, "SELECT * FROM memories WHERE id=?", [id])?
        .pop()
        .map(view))
}
pub(crate) fn save(db: &Connection, v: &Value) -> Result<Value> {
    let scope = v["apiKeyId"].as_str();
    let key = v["key"].as_str();
    let old=native::rows(db,"SELECT id,metadata FROM memories WHERE api_key_id=? AND key=? ORDER BY created_at DESC LIMIT 1",params![scope,key])?.pop();
    let now = timestamp(Utc::now());
    let id = if let Some(prev) = old {
        let mut meta = prev["metadata"].as_object().cloned().unwrap_or_default();
        meta.extend(v["metadata"].as_object().unwrap().clone());
        let id = prev["id"].as_str().unwrap();
        db.execute("UPDATE memories SET type=?,content=?,metadata=?,session_id=?,updated_at=?,expires_at=? WHERE id=?",
       params![v["type"].as_str(),v["content"].as_str(),Value::Object(meta).to_string(),v["sessionId"].as_str(),now,v["expiresAt"].as_str(),id])?;
        id.to_owned()
    } else {
        let id = Uuid::new_v4().to_string();
        db.execute("INSERT INTO memories(id,api_key_id,session_id,type,key,content,metadata,created_at,updated_at,expires_at)
       VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8,?9)",
       params![id,scope,v["sessionId"].as_str(),v["type"].as_str(),key,v["content"].as_str(),v["metadata"].to_string(),now,v["expiresAt"].as_str()])?;
        id
    };
    find(db, &id)?.ok_or_else(|| anyhow::anyhow!("Memory write failed"))
}
async fn create(State(app): State<App>, raw: Bytes) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    let v = match validated(&raw, true) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let memory = save(&tx, &v)?;
            tx.commit()?;
            Ok(Json(json!({"success":true,"id":memory})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
async fn one(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
    raw: Bytes,
) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    let data = if method == Method::PUT {
        match validated(&raw, false) {
            Ok(v) => v,
            Err(r) => return *r,
        }
    } else {
        Value::Null
    };
    app.store.run(move|db|{
   let missing=|error:Value|(StatusCode::NOT_FOUND,Json(json!({"error":error}))).into_response();
   match method{
      Method::GET=>return Ok(match find(db,&id)?{Some(v)=>Json(json!({"memory":v})).into_response(),None=>missing(json!("Not found"))}),
      Method::DELETE=>if db.execute("DELETE FROM memories WHERE id=?",[id])?==0{return Ok(missing(json!("Memory not found")))},
      Method::PUT=>{
         let n=db.execute("UPDATE memories SET key=coalesce(?,key),content=coalesce(?,content),type=coalesce(?,type),metadata=coalesce(?,metadata),updated_at=? WHERE id=?",
           params![data["key"].as_str(),data["content"].as_str(),data["type"].as_str(),data.get("metadata").map(Value::to_string),timestamp(Utc::now()),id])?;
         if n==0{return Ok(missing(json!({"message":"Memory not found"})))}
      }
      _=>return Ok(unsupported())
   }
   Ok(Json(json!({"success":true})).into_response())
 }).await.unwrap_or_else(internal)
}
fn query(db: &Connection, q: &Filters, page: i64, limit: i64, offset: i64) -> Result<Value> {
    const FILTER:&str=" FROM memories WHERE (?1 IS NULL OR api_key_id=?1) AND (?2 IS NULL OR type=?2)
   AND (?3 IS NULL OR session_id=?3)
   AND (?4 IS NULL OR json_extract(CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END,'$.category')=?4)
   AND (?5 IS NULL OR lower(content) LIKE ?5 OR lower(key) LIKE ?5)";
    let get = |name: &str| q.get(name).map(String::as_str).filter(|s| !s.is_empty());
    let scope = get("apiKeyId");
    let category = get("category").map(str::trim).filter(|s| !s.is_empty());
    let like = get("q")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{}%", s.to_lowercase()));
    let args = params![scope, get("type"), get("sessionId"), category, like];
    let mut types = BTreeMap::new();
    let mut total = 0i64;
    for (kind, n) in db
        .prepare(&format!("SELECT type,count(*) {FILTER} GROUP BY type"))?
        .query_map(args, |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?
    {
        types.insert(kind, n);
        total += n;
    }
    let sql = format!("SELECT * {FILTER} ORDER BY created_at DESC LIMIT ?6 OFFSET ?7");
    let data = native::rows(
        db,
        &sql,
        params![
            scope,
            get("type"),
            get("sessionId"),
            category,
            like,
            limit,
            offset
        ],
    )?
    .into_iter()
    .map(view)
    .collect::<Vec<_>>();
    let tokens=db.query_row("SELECT coalesce(sum((length(content)+3)/4),0) FROM memories WHERE ?1 IS NULL OR api_key_id=?1",[scope],|r|r.get::<_,i64>(0))?;
    Ok(
        json!({"data":data,"total":total,"page":page,"limit":limit,"totalPages":(total+limit-1)/limit,
 "stats":{"total":total,"byType":types,"tokensUsed":tokens,"hitRate":0,"cacheStats":{"hits":0,"misses":0}}}),
    )
}
async fn list(State(app): State<App>, Query(q): Query<Filters>) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    let number = |k: &str, d: i64| q.get(k).map_or(d, |s| s.trim().parse().unwrap_or_default());
    let (page, limit) = (number("page", 1), number("limit", 50));
    if page <= 0 || !(1..=200).contains(&limit) {
        return bad("Invalid pagination");
    }
    let (page, offset) = if q.get("offset").is_some_and(|s| !s.trim().is_empty()) {
        let offset = number("offset", 0).max(0);
        ((offset / limit).saturating_add(1), offset)
    } else {
        (page, (page - 1).saturating_mul(limit))
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let result = query(&tx, &q, page, limit, offset)?;
            tx.commit()?;
            Ok(Json(result).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
async fn health(State(app): State<App>) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    let start = Instant::now();
    let result=app.store.run(|db|{
    // Keep the probe private and roll back even on errors or a pre-existing test key.
    let tx=db.unchecked_transaction()?;
    let scope=Uuid::new_v4().to_string();
    let probe=save(&tx,&json!({"apiKeyId":scope,"sessionId":"","type":"factual","key":"__extraction_test__","content":"pipeline verification test","metadata":{}}))?;
    let filters=Filters::from([("apiKeyId".into(),scope)]);
    let found=query(&tx,&filters,1,100,0)?["data"][0]["id"]==probe["id"];
    tx.rollback()?;
    Ok(found)
 }).await;
    let latency = start.elapsed().as_millis() as u64;
    Json(match result {
        Ok(working) => json!({"working":working,"latencyMs":latency}),
        Err(_) => {
            json!({"working":false,"latencyMs":latency,"error":"Memory storage check failed"})
        }
    })
    .into_response()
}
