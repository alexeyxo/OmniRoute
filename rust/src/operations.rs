use super::*;
use axum::{
    body::{Body, Bytes, to_bytes},
    extract::{Path, Query},
    response::Redirect,
};
use hmac::{Hmac, Mac};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/combos/test", post(combo))
        .route("/api/providers/test-batch", post(batch))
        .route("/api/webhooks/{id}/test", post(webhook))
        .route("/api/rate-limit", get(redirect).post(redirect))
        .route("/api/cache", axum::routing::delete(clear))
        .route("/api/cache/entries", axum::routing::delete(clear))
        .route("/api/usage/proxy-logs", axum::routing::delete(clear))
        .route("/api/logs/export", get(export))
}
async fn redirect(uri: axum::http::Uri) -> Redirect {
    match uri.query() {
        Some(q) => Redirect::permanent(&format!("/api/rate-limits?{q}")),
        None => Redirect::permanent("/api/rate-limits"),
    }
}
async fn export(State(app): State<App>, Query(q): Query<BTreeMap<String, String>>) -> Response {
    let hours = q
        .get("hours")
        .and_then(|h| h.parse::<u32>().ok())
        .unwrap_or(24)
        .clamp(1, 168);
    let kind = q.get("type").cloned().unwrap_or_else(|| "call-logs".into());
    let table = match kind.as_str() {
        "call-logs" | "request-logs" => "call_logs",
        "proxy-logs" => "proxy_logs",
        _ => return bad("Unsupported log type"),
    };
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let logs = native::rows(
            db,
            &format!(
                "SELECT * FROM {table} WHERE unixepoch(timestamp)>unixepoch()-?*3600 ORDER BY timestamp DESC"
            ),
            [hours],
        )?;
        Ok((
            [(
                "content-disposition",
                format!("attachment; filename=omniroute-{table}-{hours}h.json"),
            )],
            Json(json!({"count":logs.len(),"estimatedCount":logs.len(),"logs":logs,"hours":hours,"type":kind})),
        )
            .into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}
pub(crate) async fn clear(
    State(app): State<App>,
    uri: axum::http::Uri,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    app.store
        .run(move |db| {
            if uri.path() == "/api/usage/proxy-logs" {
                db.execute("DELETE FROM proxy_logs", [])?;
                return Ok(Json(json!({"cleared":true})).into_response());
            }
            if q.len() > 1 {
                return Ok(bad("Use one cache filter"));
            }
            let (scope, n) = if let Some(model) = q.get("model") {
                (
                    "model",
                    db.execute("DELETE FROM semantic_cache WHERE model=?", [model])?,
                )
            } else if let Some(sig) = q.get("signature") {
                (
                    "signature",
                    db.execute("DELETE FROM semantic_cache WHERE signature=?", [sig])?,
                )
            } else if let Some(ms) = q
                .get("staleMs")
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|n| *n > 0)
            {
                (
                    "stale",
                    db.execute(
                        "DELETE FROM semantic_cache WHERE julianday(created_at)<julianday('now')-?/86400000.0",
                        [ms],
                    )?,
                )
            } else if q.is_empty() && uri.path() == "/api/cache" {
                ("all", db.execute("DELETE FROM semantic_cache", [])?)
            } else {
                return Ok(bad("Invalid cache filter"));
            };
            let result=if uri.path()=="/api/cache/entries" {json!({"ok":true,"deleted":n})} else {match scope{
                "all"=>json!({"ok":true,"cleared":n,"scope":scope}),
                "model"=>json!({"ok":true,"invalidated":n,"scope":scope,"model":q["model"]}),
                "stale"=>json!({"ok":true,"invalidated":n,"scope":scope,"maxAgeMs":q["staleMs"].parse::<i64>()?}),
                _=>json!({"ok":true,"invalidated":n,"scope":scope}),
            }};
            Ok(Json(result).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
async fn webhook(State(app): State<App>, Path(id): Path<String>) -> Response {
    let key = id.clone();
    let (url, secret) = match app
        .store
        .run(move |db| {
            Ok(db
                .query_row("SELECT url,secret FROM webhooks WHERE id=?", [key], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .optional()?)
        })
        .await
    {
        Ok(Some(v)) => v,
        Ok(None) => return admin::missing(),
        Err(e) => return internal(e),
    };
    let timestamp = chrono::Utc::now().to_rfc3339();
    let body=json!({"event":"test.ping","timestamp":timestamp,"data":{"message":"Test webhook delivery from OmniRoute","webhookId":id}}).to_string();
    let mut req = app
        .client
        .post(url)
        .timeout(Duration::from_secs(10))
        .header("User-Agent", "OmniRoute-Webhook/1.0")
        .header("content-type", "application/json")
        .header("X-Webhook-Event", "test.ping")
        .header("X-Webhook-Timestamp", &timestamp);
    if let Some(secret) = secret.filter(|s| !s.is_empty()) {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        req = req.header(
            "X-Webhook-Signature",
            format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
        );
    }
    let status = req
        .body(body)
        .send()
        .await
        .map(|r| r.status().as_u16())
        .unwrap_or(0);
    let ok = (200..300).contains(&status);
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        db.execute("UPDATE webhooks SET last_triggered_at=?,last_status=?,failure_count=CASE WHEN ? THEN 0 ELSE failure_count+1 END WHERE id=?",params![timestamp,status,ok,id])?;
        Ok(Json(json!({"delivered":ok,"status":status,"error":if ok{None}else{Some("Delivery failed")}})).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}
async fn combo(State(app): State<App>, Json(v): Json<Value>) -> Response {
    let Ok(s) = app.current().await else {
        return unsupported();
    };
    let Some(c) = s.combos.iter().find(|c| v["comboName"] == c.name) else {
        return admin::missing();
    };
    if c.models.is_empty() {
        return bad("Empty combo");
    }
    let mut results = vec![];
    for (index, entry) in c.models.iter().enumerate() {
        let model = entry.pair().0;
        let data = json!({"model":model,"messages":[{"role":"user","content":"Reply with OK"}],"max_tokens":32,"stream":false});
        let req = Request::post("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(data.to_string()))
            .unwrap();
        let start = std::time::Instant::now();
        let value = tokio::time::timeout(Duration::from_secs(20), async {
            let r = proxy::forward(State(app.clone()), req).await;
            let bytes = to_bytes(r.into_body(), 1024 * 1024).await.ok()?;
            serde_json::from_slice::<Value>(&bytes).ok()
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        let text = value["choices"][0]["message"]["content"]
            .as_str()
            .filter(|s| !s.trim().is_empty());
        let step = entry.step_id(
            &c.name,
            index,
            s.combos.iter().any(|item| item.name == model),
        );
        let provider = model.split_once('/').map(|(p, _)| p).unwrap_or("unknown");
        results.push(json!({"model":model,"provider":provider,"stepId":step,"executionKey":step,"connectionId":null,"label":null,"status":if text.is_some(){"ok"}else{"error"},"latencyMs":start.elapsed().as_millis(),"responseText":text,"error":value["error"]["message"]}));
    }
    let resolved = results.iter().find(|v| v["status"] == "ok");
    let target=resolved.map(|row|json!({"model":row["model"],"stepId":row["stepId"],"provider":row["provider"],"executionKey":row["executionKey"],"connectionId":row["connectionId"],"label":row["label"]}));
    Json(json!({"comboName":c.name,"strategy":json!(c)["strategy"],"results":results,"testedAt":chrono::Utc::now(),"testMode":"target-health-check","resolvedBy":resolved.map(|v|&v["model"]),"resolvedByTarget":target,"resolvedByExecutionKey":resolved.map(|v|&v["executionKey"])} )).into_response()
}
fn provider_group(id: &str) -> &'static str {
    static GROUPS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../provider-groups.json"))
            .expect("embedded provider groups")
    });
    for kind in ["free", "oauth"] {
        if GROUPS[kind]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == id)
        {
            return kind;
        }
    }
    if id.starts_with("openai-compatible-") || id.starts_with("anthropic-compatible-") {
        "compatible"
    } else {
        "apikey"
    }
}

async fn batch(State(app): State<App>, Json(v): Json<Value>) -> Response {
    use futures_util::{StreamExt, stream};
    let v = match validation::normalize("batch", v) {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    let mode = v["mode"].as_str().unwrap_or("");
    if mode == "provider" && !v["providerId"].is_string() {
        return bad("Missing providerId");
    }
    let connections=match app.store.run(|db|native::rows(db,"SELECT id,provider,auth_type,coalesce(nullif(name,''),nullif(email,''),provider) connection_name FROM provider_connections WHERE is_active=1 ORDER BY priority,created_at,id",[])).await{
        Ok(rows)=>rows,Err(e)=>return internal(e)
    };
    let selected = connections.into_iter().filter(|row| {
        let group = provider_group(row["provider"].as_str().unwrap_or_default());
        match mode {
            "provider" => row["provider"] == v["providerId"],
            "oauth" => matches!(group, "free" | "oauth"),
            "all" => true,
            _ => group == mode,
        }
    });
    let results: Vec<_> = stream::iter(selected)
        .map(|row| probe_connection(app.clone(), row))
        .buffered(5)
        .collect()
        .await;
    let mut report =
        json!({"mode":mode,"providerId":v["providerId"],"testedAt":chrono::Utc::now()});
    if !results.is_empty() {
        let passed = results.iter().filter(|r| r["valid"] == true).count();
        report["summary"] =
            json!({"passed":passed,"failed":results.len()-passed,"total":results.len()});
    }
    report["results"] = Value::Array(results);
    Json(report).into_response()
}

async fn probe_connection(app: App, row: Value) -> Value {
    let start = std::time::Instant::now();
    let id = row["id"].as_str().unwrap_or_default();
    let probe = async {
        let uri = format!("/api/providers/{id}/test").parse().ok()?;
        let r = providers::probe(State(app), uri, Bytes::new()).await;
        let data = to_bytes(r.into_body(), 1024 * 1024).await.ok()?;
        serde_json::from_slice::<Value>(&data).ok()
    };
    let mut item = match tokio::time::timeout(std::time::Duration::from_secs(30), probe).await {
        Ok(Some(v)) if v.is_object() => v,
        Ok(_) => json!({"error":"Provider test unavailable"}),
        Err(_) => json!({"error":"Connection test timed out after 30s"}),
    };
    item["valid"] = json!(item["valid"] == true);
    item["connectionId"] = json!(id);
    item["connectionName"] = row["connectionName"].clone();
    item["provider"] = row["provider"].clone();
    item["authType"] = row["authType"].clone();
    item["latencyMs"] = json!(start.elapsed().as_millis());
    item["testedAt"] = json!(chrono::Utc::now());
    for field in ["error", "diagnosis", "statusCode"] {
        item.as_object_mut()
            .unwrap()
            .entry(field)
            .or_insert(Value::Null);
    }
    item
}
