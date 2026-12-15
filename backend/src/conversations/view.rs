use super::*;
use axum::extract::{Path, Query};
use rusqlite::{OptionalExtension, Row};
use std::collections::HashMap;

type Pairs = Vec<(String, String)>;
fn number(pairs: &Pairs, name: &str, empty_zero: bool) -> Option<f64> {
    let raw = &pairs.iter().find(|(k, _)| k == name)?.1;
    if raw.is_empty() && !empty_zero {
        return None;
    }
    if raw.trim().is_empty() {
        return Some(0.);
    }
    raw.trim().parse::<f64>().ok().filter(|n| n.is_finite())
}

fn failed(message: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error":message})),
    )
        .into_response()
}

fn decode(row: &Row<'_>, field: &str) -> rusqlite::Result<Value> {
    Ok(row
        .get::<_, Option<String>>(field)?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

fn stalled(response: &Value, last: &str) -> bool {
    if !response.is_object() {
        return false;
    }
    let summary = &response["summary"];
    let incomplete = response["_truncated"] == true
        || summary["status"]
            .as_str()
            .or_else(|| response["status"].as_str())
            .is_some_and(|s| s != "completed")
        || summary["output"]
            .as_array()
            .or_else(|| response["output"].as_array())
            .is_none_or(|a| a.is_empty() || a.iter().any(|entry| entry["type"] == "function_call"));
    incomplete
        && chrono::DateTime::parse_from_rfc3339(last).is_ok_and(|d| {
            chrono::Utc::now().signed_duration_since(d) > chrono::Duration::minutes(5)
        })
}

// A single row per conversation, including when two attempts ended in
// the same millisecond. Keep request contents out of the returned summary.
const BASE:&str="SELECT ac.*,cl.id call_id,cl.model,cl.provider,cl.status,cl.api_key_id last_owner,
    d.client_request,d.client_response,d.translated_request
    FROM agentic_conversations ac
    LEFT JOIN call_logs cl ON cl.rowid=(SELECT rowid FROM call_logs WHERE session_tag=ac.id
        ORDER BY timestamp DESC,rowid DESC LIMIT 1)
    LEFT JOIN request_detail_logs d ON d.rowid=(SELECT rowid FROM request_detail_logs WHERE call_log_id=cl.id ORDER BY rowid DESC LIMIT 1)";
const MULTI: &str =
    "EXISTS(SELECT 1 FROM conversation_turn_nodes WHERE conversation_id=ac.id LIMIT 1 OFFSET 1)";

fn summary(
    db: &Connection,
    row: &Row<'_>,
    pending: &HashMap<String, String>,
) -> rusqlite::Result<Value> {
    let text = |field: &str| row.get::<_, Option<String>>(field);
    let id: String = row.get("id")?;
    let last: String = row.get("last_seen_at")?;
    let active = pending.get(&id);
    let client = decode(row, "client_request")?;
    let translated = decode(row, "translated_request")?;
    let previous = client["previous_response_id"]
        .as_str()
        .or_else(|| translated["previous_response_id"].as_str());
    let continuation = if let (Some(prev), Some(owner)) =
        (previous.filter(|s| !s.is_empty()), text("last_owner")?)
    {
        db.query_row("SELECT EXISTS(SELECT 1 FROM request_detail_logs d JOIN call_logs c ON c.id=d.call_log_id
            WHERE c.api_key_id=?1 AND CASE WHEN json_valid(d.client_response) THEN json_extract(d.client_response,'$.id')=?2 ELSE 0 END)",params![owner,prev],|r|r.get::<_,bool>(0))?
    } else {
        false
    };
    Ok(json!({
        "id":id,"apiKeyId":text("api_key_id")?,"fingerprintHash":text("fingerprint_hash")?,
        "firstSeenAt":text("first_seen_at")?,"lastSeenAt":last,"turnCount":row.get::<_,i64>("turn_count")?,
        "lastCallLogId":text("call_id")?,"lastModel":text("model")?,"lastProvider":text("provider")?,
        "lastStatus":row.get::<_,Option<i64>>("status")?,"isActive":active.is_some(),"activeCallLogId":active,
        "isGenuineContinuation":continuation,
        "isStalled":active.is_none() && stalled(&decode(row,"client_response")?,&last)
    }))
}

fn active(app: &App) -> HashMap<String, String> {
    app.server
        .as_ref()
        .and_then(|s| s.conversations.lock().ok())
        .map(|entries| entries.iter().cloned().collect())
        .unwrap_or_default()
}

pub(super) async fn list(State(app): State<App>, Query(q): Query<Pairs>) -> Response {
    let limit = number(&q, "limit", true).unwrap_or(50.).clamp(1., 200.);
    let offset = number(&q, "offset", true).unwrap_or_default().max(0.);
    let pending = active(&app);
    let result = app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let total: i64 = tx.query_row(
                &format!("SELECT count(*) FROM agentic_conversations ac WHERE {MULTI}"),
                [],
                |row| row.get(0),
            )?;
            let mut stmt = tx.prepare(&format!(
                "{BASE} WHERE {MULTI} ORDER BY ac.last_seen_at DESC LIMIT ? OFFSET ?"
            ))?;
            let rows = stmt
                .query_map(params![limit, offset], |r| summary(&tx, r, &pending))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(json!({"conversations":rows,"total":total}))
        })
        .await;
    match result {
        Ok(body) => Json(body).into_response(),
        Err(_) => failed("Failed to fetch conversations"),
    }
}

pub(super) async fn detail(State(app): State<App>, Path(id): Path<String>) -> Response {
    let pending = active(&app);
    match app
        .store
        .run(move |db| {
            Ok(db
                .query_row(&format!("{BASE} WHERE ac.id=?"), [id], |r| {
                    summary(db, r, &pending)
                })
                .optional()?)
        })
        .await
    {
        Ok(Some(row)) => Json(json!({"conversation":row})).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({"error":"Not found"}))).into_response(),
        Err(_) => failed("Failed to fetch conversation"),
    }
}

struct Node {
    data: Value,
    hash: String,
    correlation: Option<String>,
}

fn page(db: &Connection, id: &str, q: &Pairs) -> Result<(Vec<Node>, bool)> {
    let limit = number(q, "limit", false)
        .filter(|n| *n > 0.)
        .unwrap_or(20.)
        .clamp(1., 500.);
    let after = number(q, "afterSeq", false);
    let before = number(q, "beforeSeq", false);
    let sql = if after.is_some() {
        "SELECT rowid seq,* FROM conversation_turn_nodes WHERE conversation_id=?1 AND rowid>?2 ORDER BY rowid ASC LIMIT ?3"
    } else {
        "SELECT rowid seq,* FROM conversation_turn_nodes WHERE conversation_id=?1 AND (?2 IS NULL OR rowid<?2) ORDER BY rowid DESC LIMIT ?3"
    };
    let bound = if after.is_some() { -1. } else { limit + 1. };
    let mut stmt = db.prepare(sql)?;
    let mut nodes = stmt
        .query_map(params![id, after.or(before), bound], |r| {
            let text = |column: &str| r.get::<_, Option<String>>(column);
            Ok(Node {
                data: json!({"id":text("id")?,"seq":r.get::<_,i64>("seq")?,"role":text("role")?,
             "firstSeenAt":text("first_seen_at")?,"parentId":text("parent_id")?,
             "blockKind":"text","textPreview":"","toolName":null}),
                hash: r.get("content_hash")?,
                correlation: text("last_correlation_id")?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = after.is_none() && nodes.len() > limit as usize;
    if more {
        nodes.pop();
    }
    if after.is_none() {
        nodes.reverse()
    }
    Ok((nodes, more))
}

// Use the bounded, opt-in native detail log. Nodes never retain a second
// transcript, so purging logs also removes the text exposed by this API.
fn content(db: &Connection, nodes: &mut [Node]) -> Result<()> {
    let mut wanted: HashMap<_, Vec<usize>> = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for (i, n) in nodes.iter().enumerate() {
        wanted.entry(n.hash.clone()).or_default().push(i);
    }
    let mut stmt=db.prepare("SELECT d.client_request,d.translated_request FROM call_logs c JOIN request_detail_logs d ON d.call_log_id=c.id
        WHERE c.correlation_id=? ORDER BY c.timestamp ASC LIMIT 1")?;
    for i in 0..nodes.len() {
        if wanted.is_empty() {
            break;
        }
        let Some(corr) = nodes[i]
            .correlation
            .clone()
            .filter(|s| seen.insert(s.clone()))
        else {
            continue;
        };
        let Some(bodies) = stmt
            .query_row([corr], |r| {
                Ok([
                    decode(r, "client_request")?,
                    decode(r, "translated_request")?,
                ])
            })
            .optional()?
        else {
            continue;
        };
        for body in bodies {
            for turn in turns::extract(&body) {
                if let Some(indices) = wanted.remove(&turn.digest()) {
                    for j in indices {
                        let node = &mut nodes[j].data;
                        node["textPreview"] = json!(turn.text);
                        node["blockKind"] = json!(turn.kind);
                        node["toolName"] = json!(turn.name);
                    }
                }
            }
        }
    }
    Ok(())
}
pub(super) async fn tree(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(q): Query<Pairs>,
) -> Response {
    let result = app
        .store
        .run(move |db| {
            let (mut nodes, more) = page(db, &id, &q)?;
            content(db, &mut nodes)?;
            Ok(json!({"nodes":nodes.into_iter().map(|n|n.data).collect::<Vec<_>>(),"hasMore":more}))
        })
        .await;
    match result {
        Ok(body) => Json(body).into_response(),
        Err(_) => failed("Failed to fetch conversation"),
    }
}
