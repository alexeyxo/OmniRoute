pub(crate) mod catalog;
pub(crate) mod discovery;
mod execution;
mod insights;
use super::*;
use crate::native::rows;
use axum::{body::to_bytes, extract::Query, http::Method};
use rusqlite::{Connection, params};
use std::collections::BTreeMap;
use uuid::Uuid;

pub fn routes() -> Router<App> {
    let mut app = Router::new()
        .route("/api/agent-skills", get(catalog::list))
        .route(
            "/api/agent-skills/generate",
            post(catalog::generate::handle),
        )
        .route("/api/agent-skills/coverage", get(catalog::coverage))
        .route("/api/agent-skills/{id}", get(catalog::detail))
        .route("/api/agent-skills/{id}/raw", get(catalog::raw))
        .route("/a2a", post(a2a))
        .route("/.well-known/agent.json", get(discovery::serve))
        .route("/.well-known/agent-card.json", get(discovery::serve))
        .route(
            "/api/tunnels/cloudflared",
            get(tunnel::handle).post(tunnel::handle),
        )
        .route("/api/a2a/tasks/{id}/cancel", post(read))
        .route("/api/mcp/restart", post(restart_mcp))
        .route("/api/mcp/stream", post(mcp).get(session).delete(session))
        .route("/api/acp/agents", get(read).post(read).delete(read))
        .route("/api/mcp/sse", get(open_stream).post(send_stream))
        .route("/api/skills/executions", get(read).post(skills::execute))
        .route("/api/skills/{id}", axum::routing::put(read).delete(read));
    for path in [
        "/api/a2a/status",
        "/api/a2a/tasks",
        "/api/a2a/tasks/{id}",
        "/api/mcp/tools",
        "/api/mcp/audit",
        "/api/mcp/audit/stats",
        "/api/mcp/status",
        "/api/skills",
        "/api/cli-tools/status",
        "/api/cli-tools/runtime/{toolId}",
    ] {
        app = app.route(path, get(read))
    }
    app
}
fn installed(binary: &str) -> Option<std::path::PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(binary))
        .find(|path| path.is_file())
}
pub fn runtime(id: &str, binary: &str) -> Value {
    let path = installed(binary);
    #[cfg(unix)]
    let runnable = path
        .as_ref()
        .and_then(|p| p.metadata().ok())
        .is_some_and(|m| {
            use std::os::unix::fs::PermissionsExt;
            m.permissions().mode() & 0o111 != 0
        });
    #[cfg(not(unix))]
    let runnable = path.is_some();
    json!({"id":id,"name":id,"toolId":id,"binary":binary,"installed":path.is_some(),"runnable":runnable,"commandPath":path,"command":binary,"protocol":"stdio","spawnArgs":[],"isCustom":false})
}
pub(crate) fn cli_availability<'a>(id: &str, items: &'a Value) -> (Value, Option<&'a str>) {
    let binaries = items.as_array().unwrap();
    let command = binaries
        .iter()
        .filter_map(Value::as_str)
        .find(|bin| installed(bin).is_some())
        .or_else(|| binaries.first().and_then(Value::as_str));
    let found = command.map(|bin| runtime(id, bin));
    let available = found.as_ref().is_none_or(|r| r["installed"] == true);
    let runnable = found.as_ref().is_none_or(|r| r["runnable"] == true);
    let reason = if command.is_none() {
        Some("not_required")
    } else if !available {
        Some("not_found")
    } else if !runnable {
        Some("not_executable")
    } else {
        None
    };
    (
        json!({"installed":available,"runnable":runnable,"command":command,"reason":reason}),
        command,
    )
}
async fn cli_status(path: &str) -> Response {
    let commands = billing::PUBLIC["commands"].as_object().unwrap();
    let detail = path.strip_prefix("/api/cli-tools/runtime/");
    let mut all = json!({});
    for (id, items) in commands {
        if detail.is_some_and(|wanted| wanted != id) {
            continue;
        }
        let (mut row, command) = cli_availability(id, items);
        row["commandPath"] = json!(command.filter(|_| row["installed"] == true));
        let available = row["installed"] == true;
        let runnable = row["runnable"] == true;
        if detail.is_some() {
            row["toolId"] = json!(id);
            row["runtimeMode"] = json!("auto");
            row["requiresBinary"] = json!(command.is_some());
            row["configPath"] = json!(
                cli::names(id)
                    .first()
                    .and_then(|file| cli::cli_root().ok().map(|root| root.join(file)))
            );
            row["message"] = json!(if command.is_none() {
                "This integration is guide-based and does not require a local CLI binary"
            } else if runnable {
                "CLI detected and runnable"
            } else if available {
                "CLI detected but not runnable"
            } else {
                "CLI not detected"
            });
            if let Some(bin) = command
                .filter(|cmd| runnable && matches!(*cmd, "codex" | "claude"))
                .and_then(installed)
                .filter(|p| p.is_absolute())
            {
                let mut child = tokio::process::Command::new(bin);
                child
                    .arg("--version")
                    .kill_on_drop(true)
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                if let Ok(Ok(output)) =
                    tokio::time::timeout(std::time::Duration::from_secs(4), child.output()).await
                    && output.status.success()
                {
                    row["version"] = json!(
                        String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(160)
                            .collect::<String>()
                    );
                }
            }
            return Json(row).into_response();
        }
        if matches!(
            id.as_str(),
            "claude" | "codex" | "droid" | "openclaw" | "cline" | "kilo" | "hermes" | "qwen"
        ) {
            row["configStatus"] = json!(if !runnable {
                "not_installed"
            } else {
                cli::configuration_status(id).unwrap_or("unknown")
            });
        }
        all[id] = row;
    }
    if detail.is_some() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"Unsupported CLI tool"})),
        )
            .into_response();
    }
    Json(all).into_response()
}

pub fn expire_tasks(db: &Connection) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute("UPDATE a2a_tasks SET state='failed',updated_at=datetime('now'),completed_at=datetime('now') WHERE state IN ('submitted','working') AND julianday(expires_at)<=julianday('now')",[])?;
    tx.execute("DELETE FROM a2a_tasks WHERE julianday(expires_at)<=julianday('now') AND state IN ('completed','failed','canceled','cancelled') AND julianday(updated_at)<julianday('now','-10 minutes')",[])?;
    tx.commit()?;
    Ok(())
}
fn task(db: &Connection, id: &str, cancel: bool) -> Result<Option<Value>> {
    db.execute("UPDATE a2a_tasks SET state='failed',updated_at=datetime('now'),completed_at=datetime('now') WHERE id=? AND state IN ('submitted','working') AND julianday(expires_at)<=julianday('now')",[id])?;
    if cancel {
        db.execute("UPDATE a2a_tasks SET state='cancelled',updated_at=datetime('now'),completed_at=datetime('now') WHERE id=? AND state IN ('submitted','working')",[id])?;
    }
    rows(db, "SELECT * FROM a2a_tasks WHERE id=?", [id])?
        .pop()
        .map(|v| task_view(db, v))
        .transpose()
}
fn task_stats(db: &Connection, active_streams: usize) -> Result<Value> {
    let mut stats = rows(
        db,
        "SELECT count(*) total,
        count(*) FILTER(WHERE state='submitted') submitted,
        count(*) FILTER(WHERE state='working') working,
        count(*) FILTER(WHERE state='completed') completed,
        count(*) FILTER(WHERE state='failed') failed,
        count(*) FILTER(WHERE state IN ('canceled','cancelled')) cancelled,
        strftime('%Y-%m-%dT%H:%M:%fZ',max(julianday(updated_at))) last_task_at
        FROM a2a_tasks",
        [],
    )?
    .pop()
    .unwrap();
    // Keep the old flat counters for existing native clients.
    stats["counts"] = json!({"submitted":stats["submitted"],"working":stats["working"],
       "completed":stats["completed"],"failed":stats["failed"],"cancelled":stats["cancelled"]});
    stats["activeStreams"] = json!(active_streams);
    Ok(stats)
}
fn task_view(db: &Connection, mut v: Value) -> Result<Value> {
    if v["state"] == "canceled" {
        v["state"] = json!("cancelled");
    }
    v["skill"] = v["skillId"].clone();
    for (a, b) in [("inputJson", "input"), ("outputJson", "artifacts")] {
        if let Some(s) = v[a].as_str() {
            v[b] = serde_json::from_str(s).unwrap_or_default();
        }
    }
    // Older tasks and requests with no-log policies have no stored input.
    if !v["input"].is_object() {
        v["input"] = json!({});
    }
    if !v["input"]["messages"].is_array() {
        v["input"]["messages"] = json!([]);
    }
    if !v["artifacts"].is_array() {
        v["artifacts"] = json!([]);
    }
    let mut stmt=db.prepare_cached("SELECT strftime('%Y-%m-%dT%H:%M:%fZ',created_at),event_type,data_json FROM a2a_task_events WHERE task_id=? ORDER BY id")?;
    let events = stmt
        .query_map([v["id"].as_str().unwrap_or_default()], |r| {
            let state: String = r.get(1)?;
            let mut event = json!({"timestamp":r.get::<_,Option<String>>(0)?,
            "state":if state=="canceled" {"cancelled"} else {&state}});
            if let Some(data) = r.get::<_, Option<String>>(2)?
                && let Ok(data) = serde_json::from_str::<Value>(&data)
                && let Some(message) = data["message"].as_str()
            {
                event["message"] = message.into();
            }
            Ok(event)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    v["events"] = events.into();
    Ok(v)
}
async fn transport(app: &App, expected: &str) -> std::result::Result<Arc<Snapshot>, Response> {
    let snapshot = app.current().await.map_err(internal)?;
    if snapshot.settings.get("mcpEnabled") != Some(&json!(true)) {
        return Err(error(StatusCode::SERVICE_UNAVAILABLE, "MCP is disabled"));
    }
    if snapshot
        .settings
        .get("mcpTransport")
        .and_then(Value::as_str)
        != Some(expected)
    {
        return Err(bad(format!("MCP transport must be {expected}")));
    }
    Ok(snapshot)
}
fn mcp_stats(db: &Connection) -> Result<Value> {
    let mut stats=rows(db,"SELECT count(*) total_calls,coalesce(avg(CASE WHEN success=1 THEN 1.0 ELSE 0.0 END),0) success_rate,coalesce(avg(duration_ms),0) avg_duration_ms FROM mcp_tool_audit WHERE unixepoch(created_at)>unixepoch()-86400",[])?.pop().unwrap();
    stats["topTools"] = json!(rows(
        db,
        "SELECT tool_name tool,count(*) count FROM mcp_tool_audit WHERE unixepoch(created_at)>unixepoch()-86400 GROUP BY tool_name ORDER BY count DESC,tool_name LIMIT 10",
        []
    )?);
    Ok(stats)
}
async fn read(
    peer: auth::Peer,
    headers: axum::http::HeaderMap,
    State(app): State<App>,
    uri: axum::http::Uri,
    method: Method,
    Query(q): Query<BTreeMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if uri.path().starts_with("/api/cli-tools/") {
        if !auth::host_operator(auth::address(&peer), &headers) {
            return error(StatusCode::FORBIDDEN, "Local access required");
        }
        return cli_status(uri.path()).await;
    }
    let port = app.server.as_ref().unwrap().port;
    let data = app.server.as_ref().unwrap().data.clone();
    let heartbeat = if uri.path() == "/api/mcp/status" {
        stdio::read(&data).await
    } else {
        Value::Null
    };
    let active_streams = app
        .server
        .as_ref()
        .unwrap()
        .a2a_streams
        .load(std::sync::atomic::Ordering::Relaxed);
    let http = if uri.path() == "/api/mcp/status" {
        http_status(&app, false).await
    } else {
        Value::Null
    };
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let path = uri.path();
        let limit = q
            .get("limit")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(50)
            .clamp(1, 200);
        let offset = q
            .get("offset")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let data = match path {
            "/api/a2a/status" => {
                let enabled =
                    dashboard::values(db, "settings")?.get("a2aEnabled") == Some(&json!(true));
                let tasks = task_stats(db, active_streams)?;
                if enabled {
                    let card = discovery::card(&format!("http://127.0.0.1:{port}"), false);
                    let agent = json!({"name":card["name"],"description":card["description"],"version":card["version"],"url":card["url"]});
                    json!({"status":"ok","enabled":true,"online":true,"agent":agent,"tasks":tasks,"skills":card["skills"],"capabilities":card["capabilities"]})
                } else {
                    json!({"status":"disabled","enabled":false,"online":false,"tasks":tasks,"agent":null,"skills":[],"capabilities":null})
                }
            }
            "/api/a2a/tasks" => {
                let state = q.get("state").map(|s| {
                    if s == "canceled" {
                        "cancelled"
                    } else {
                        s.as_str()
                    }
                });
                let skill = q.get("skill");
                let filter = "FROM a2a_tasks WHERE (?1 IS NULL OR state=?1 OR (?1='cancelled' AND state='canceled')) AND (?2 IS NULL OR skill_id=?2)";
                let total: u64 = db.query_row(
                    &format!("SELECT count(*) {filter}"),
                    params![state, skill],
                    |r| r.get(0),
                )?;
                let tasks = rows(
                    db,
                    &format!("SELECT * {filter} ORDER BY created_at DESC LIMIT ?3 OFFSET ?4"),
                    params![state, skill, limit, offset],
                )?
                .into_iter()
                .map(|v| task_view(db, v))
                .collect::<Result<Vec<_>>>()?;
                json!({"tasks":tasks,"total":total,"limit":limit,"offset":offset})
            }
            p if p.starts_with("/api/a2a/tasks/") => {
                let id = path.split('/').nth(4).unwrap();
                if method == Method::POST {
                    let Some(current) = task(db, id, false)? else {
                        return Ok(admin::missing());
                    };
                    if !matches!(current["state"].as_str(), Some("submitted" | "working")) {
                        return Ok(bad("Cannot cancel a finished task"));
                    }
                }
                let Some(t) = task(db, id, method == Method::POST)? else {
                    return Ok(admin::missing());
                };
                if method == Method::POST {
                    json!({"task":{"id":t["id"],"state":t["state"]}})
                } else {
                    json!({"task":t})
                }
            }
            "/api/mcp/status" => {
                let s = dashboard::values(db, "settings")?;
                let selected = s
                    .get("mcpTransport")
                    .and_then(Value::as_str)
                    .unwrap_or("stdio");
                let enabled = s.get("mcpEnabled") == Some(&json!(true));
                let online = enabled
                    && if selected == "stdio" {
                        stdio::online(&heartbeat)
                    } else {
                        http["transport"] == selected
                    };
                let mut activity = mcp_stats(db)?;
                activity["totalCalls24h"] = activity
                    .as_object_mut()
                    .unwrap()
                    .remove("totalCalls")
                    .unwrap();
                let last = rows(
                    db,
                    "SELECT created_at,tool_name FROM mcp_tool_audit ORDER BY id DESC LIMIT 1",
                    [],
                )?
                .pop()
                .unwrap_or_default();
                activity["lastCallAt"] = last["createdAt"].clone();
                activity["lastCallTool"] = last["toolName"].clone();
                json!({"status":if online{"online"}else{"offline"},"online":online,"enabled":enabled,"scopesEnforced":std::env::var("OMNIROUTE_MCP_ENFORCE_SCOPES").as_deref()==Ok("true"),"transport":selected,"heartbeatPath":stdio::path(&data),"heartbeat":heartbeat,"activity":activity,"httpTransport":http})
            }
            "/api/mcp/tools" => mcp::dashboard(),
            "/api/mcp/audit" => {
                let tool = q.get("tool");
                let key = q.get("apiKeyId");
                let ok = q.get("success").map(|s| s == "true" || s == "1");
                let from = "FROM mcp_tool_audit WHERE (?1 IS NULL OR tool_name=?1) AND (?2 IS NULL OR api_key_id=?2) AND (?3 IS NULL OR success=?3)";
                let total: u64 = db.query_row(
                    &format!("SELECT count(*) {from}"),
                    params![tool, key, ok],
                    |r| r.get(0),
                )?;
                let entries = rows(
                    db,
                    &format!("SELECT * {from} ORDER BY id DESC LIMIT ?4 OFFSET ?5"),
                    params![tool, key, ok, limit, offset],
                )?;
                json!({"total":total,"entries":entries,"limit":limit,"offset":offset})
            }
            "/api/mcp/audit/stats" => mcp_stats(db)?,
            "/api/skills" | "/api/skills/executions" => skills::list(db, path, &q, limit)?,
            p if p.starts_with("/api/skills/") => {
                let id = path.rsplit('/').next().unwrap();
                let mut result = json!({"success":true});
                let n = if method == Method::PUT {
                    let v: Value = serde_json::from_slice(&body).unwrap_or_default();
                    let enabled = v["enabled"].as_bool();
                    let mode = v["mode"].as_str();
                    if (v.get("enabled").is_some() && enabled.is_none())
                        || (v.get("mode").is_some() && !matches!(mode, Some("on" | "off" | "auto")))
                    {
                        return Ok(bad("Invalid skill settings"));
                    }
                    if let Some(flag) = enabled {
                        result["enabled"] = json!(flag);
                    }
                    if let Some(state) = mode {
                        result["mode"] = json!(state);
                    }
                    let Some(state) =
                        mode.or_else(|| enabled.map(|flag| if flag { "on" } else { "off" }))
                    else {
                        return Ok(bad("No update payload provided"));
                    };
                    db.execute(
                        "UPDATE skills SET enabled=?,mode=?,updated_at=datetime('now') WHERE id=?",
                        params![state != "off", state, id],
                    )?
                } else {
                    db.execute("DELETE FROM skills WHERE id=?", [id])?
                };
                if n == 0 {
                    return Ok(admin::missing());
                }
                result
            }
            _ => {
                let mut statuses = json!({});
                for binary in [
                    "codex", "claude", "goose", "gemini", "openclaw", "aider", "opencode", "cline",
                    "qwen", "forge", "kilo", "droid",
                ] {
                    let id = match binary {
                        "gemini" => "gemini-cli",
                        "qwen" => "qwen-code",
                        _ => binary,
                    };
                    statuses[id] = runtime(id, binary)
                }
                return acp(db, method, &q, &body, statuses);
            }
        };
        Ok(Json(data).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}
pub(crate) fn rpc_error(id: &Value, code: i32, message: &str) -> Response {
    Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})).into_response()
}
pub(crate) fn rpc(id: &Value, result: Value) -> Response {
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}
pub struct Session {
    started: i64,
    last: std::time::Instant,
    closed: tokio::sync::watch::Sender<()>,
    mode: &'static str,
}
type SessionMap = BTreeMap<Uuid, Session>;
pub struct SseClient {
    started: i64,
    tx: tokio::sync::mpsc::Sender<String>,
}

// Always acquire these locks in the same order. Dropping the senders
// terminates open response streams without interrupting the gateway.
async fn http_status(app: &App, restart: bool) -> Value {
    let mut sessions = sessions(app).await;
    let mut streams = app.server.as_ref().unwrap().streams.lock().await;
    if restart {
        sessions.clear();
        streams.clear();
    } else {
        streams.retain(|_, c| !c.tx.is_closed());
    }
    let now = chrono::Utc::now().timestamp_millis();
    let times = sessions
        .values()
        .filter(|s| s.mode == "streamable-http")
        .map(|s| s.started);
    let oldest = times.clone().min();
    let newest = times.clone().max();
    let count = times.count();
    let sse = streams
        .values()
        .map(|s| s.started)
        .chain(
            sessions
                .values()
                .filter(|s| s.mode == "sse")
                .map(|s| s.started),
        )
        .min();
    let start = oldest.or(sse);
    let transport = if oldest.is_some() {
        Some("streamable-http")
    } else {
        sse.map(|_| "sse")
    };
    json!({"online":start.is_some(),"transport":transport,"startedAt":start,
        "uptime":start.map(|t|format!("{}s",(now-t).max(0)/1000)),
        "sessionCount":count,"oldestSessionAt":oldest,"newestSessionAt":newest})
}

async fn restart_mcp(State(app): State<App>) -> Response {
    let snapshot = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    if snapshot.settings.get("mcpEnabled") != Some(&Value::Bool(true)) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"MCP is disabled; enable it first (`omniroute mcp enable`)."})),
        )
            .into_response();
    }
    let mode = snapshot
        .settings
        .get("mcpTransport")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("stdio");
    if mode == "stdio" {
        let message = concat!(
            "MCP restart is not supported for the stdio transport — stdio clients spawn their ",
            "own subprocess with no in-process handle to restart. Switch to sse/streamable-http ",
            "(`omniroute mcp enable --transport sse`) or restart the client instead."
        );
        return (StatusCode::NOT_IMPLEMENTED, Json(json!({"error":message}))).into_response();
    }
    let status = http_status(&app, true).await;
    Json(json!({"status":"restarted","enabled":true,"transport":mode,"httpTransport":status}))
        .into_response()
}
pub type Sessions = Mutex<SessionMap>;
fn session_id(h: &axum::http::HeaderMap) -> Option<Uuid> {
    h.get("mcp-session-id")?.to_str().ok()?.parse().ok()
}
async fn sessions(app: &App) -> tokio::sync::MutexGuard<'_, SessionMap> {
    let mut map = app.server.as_ref().unwrap().sessions.lock().await;
    map.retain(|_, entry| entry.last.elapsed() < Duration::from_secs(900));
    map
}
async fn mcp(
    State(app): State<App>,
    caller: Option<axum::Extension<mcp::Caller>>,
    headers: axum::http::HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    if let Some(axum::Extension(caller)) = caller {
        let snapshot = match transport(&app, "streamable-http").await {
            Ok(s) => s,
            Err(r) => return r,
        };
        if request["jsonrpc"] != "2.0" {
            return rpc_error(&request["id"], -32600, "Invalid JSON-RPC version");
        }
        return execute_scoped(app, request, snapshot, Some(&caller)).await;
    }
    rpc_session(app, headers, request, "streamable-http").await
}
async fn rpc_session(
    app: App,
    headers: axum::http::HeaderMap,
    request: Value,
    mode: &'static str,
) -> Response {
    let snapshot = match transport(&app, mode).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let init = request["method"] == "initialize"
        && request["jsonrpc"] == "2.0"
        && !request["id"].is_null();
    if headers.contains_key("mcp-session-id") {
        let Some(id) = session_id(&headers) else {
            return bad("Invalid MCP session");
        };
        let mut map = sessions(&app).await;
        let Some(entry) = map.get_mut(&id).filter(|x| x.mode == mode) else {
            return admin::missing();
        };
        entry.last = std::time::Instant::now();
    }
    let mut response = dispatch(app.clone(), request, snapshot).await;
    if response.status() == StatusCode::OK
        && headers
            .get("accept")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|a| a.split(',').any(|v| v.trim() == "text/event-stream"))
    {
        use axum::response::{Sse, sse::Event};
        let Ok(bytes) = to_bytes(response.into_body(), 4 * 1024 * 1024).await else {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "MCP response too large");
        };
        let event = Event::default()
            .event("message")
            .data(String::from_utf8_lossy(&bytes));
        response = Sse::new(futures_util::stream::once(async move {
            Ok::<_, std::convert::Infallible>(event)
        }))
        .into_response();
    }
    if init && response.status() == StatusCode::OK {
        let mut map = sessions(&app).await;
        map.retain(|_, entry| entry.mode == mode);
        if map.len() >= 128 {
            return error(StatusCode::TOO_MANY_REQUESTS, "Too many MCP sessions");
        }
        let id = Uuid::new_v4();
        map.insert(
            id,
            Session {
                started: chrono::Utc::now().timestamp_millis(),
                last: std::time::Instant::now(),
                closed: tokio::sync::watch::channel(()).0,
                mode,
            },
        );
        response
            .headers_mut()
            .insert("mcp-session-id", id.to_string().parse().unwrap());
    }
    response
}
async fn session(
    State(app): State<App>,
    method: Method,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(r) = transport(&app, "streamable-http").await {
        return r;
    }
    let Some(id) = session_id(&headers) else {
        return bad("Missing MCP session");
    };
    if method == Method::DELETE {
        let mut map = sessions(&app).await;
        return if map.get(&id).is_some_and(|x| x.mode == "streamable-http") {
            map.remove(&id);
            (StatusCode::OK, [("mcp-session-id", id.to_string())]).into_response()
        } else {
            admin::missing()
        };
    }
    session_stream(&app, &headers, "streamable-http").await
}
async fn session_stream(app: &App, headers: &axum::http::HeaderMap, mode: &str) -> Response {
    use axum::response::{
        Sse,
        sse::{Event, KeepAlive},
    };
    let Some(id) = session_id(headers) else {
        return bad("Invalid session");
    };
    let mut closed = {
        let mut map = sessions(app).await;
        let Some(entry) = map.get_mut(&id).filter(|x| x.mode == mode) else {
            return admin::missing();
        };
        if entry.closed.receiver_count() > 0 {
            return error(StatusCode::CONFLICT, "Stream already open");
        }
        entry.last = std::time::Instant::now();
        entry.closed.subscribe()
    };
    let mut stop = app.server.as_ref().unwrap().shutdown.subscribe();
    let events = async_stream::stream! {
        yield Ok::<_,std::convert::Infallible>(Event::default().comment("connected"));
        tokio::select!{_=stop.changed()=>(),_=closed.changed()=>(),_=tokio::time::sleep(Duration::from_secs(900))=>()}
    };
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}
async fn dispatch(app: App, request: Value, snapshot: Arc<Snapshot>) -> Response {
    let id = &request["id"];
    if request["jsonrpc"] != "2.0" {
        return rpc_error(id, -32600, "Invalid JSON-RPC version");
    }
    execute_scoped(app, request, snapshot, None).await
}
pub(super) async fn execute_scoped(
    app: App,
    request: Value,
    snapshot: Arc<Snapshot>,
    caller: Option<&mcp::Caller>,
) -> Response {
    let id = &request["id"];
    match request["method"].as_str() {
        Some("initialize") => rpc(
            id,
            json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"omniroute","version":env!("CARGO_PKG_VERSION")}}),
        ),
        Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
        Some("ping") => rpc(id, json!({})),
        Some("tools/list") => rpc(id, json!({"tools":mcp::scoped_tools(caller)})),
        Some("tools/call") => mcp::call(app, snapshot, id, &request["params"], caller).await,
        _ => rpc_error(id, -32601, "Method not found"),
    }
}
async fn a2a(
    headers: axum::http::HeaderMap,
    State(app): State<App>,
    policy: Option<axum::Extension<keys::Policy>>,
    Json(req): Json<Value>,
) -> Response {
    let id = &req["id"];
    let args = &req["params"];
    if req["jsonrpc"] != "2.0" {
        return rpc_error(id, -32600, "Invalid JSON-RPC version");
    }
    let owner = policy.as_ref().map(|p| p.id.clone());
    match req["method"].as_str() {
        Some("tasks/get" | "tasks/cancel") => {
            let Some(task_id) = args["taskId"]
                .as_str()
                .or_else(|| args["id"].as_str())
                .map(String::from)
            else {
                return rpc_error(id, -32602, "Missing task id");
            };
            let cancel = req["method"] == "tasks/cancel";
            match app
                .store
                .run(move |db| {
                    if !db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM a2a_tasks WHERE id=? AND api_key_id IS ?)",
                        params![task_id, owner],
                        |r| r.get::<_, bool>(0),
                    )? {
                        return Ok(None);
                    }
                    task(db, &task_id, cancel)
                })
                .await
            {
                Ok(Some(mut t)) => {
                    t["task"] = t.clone();
                    rpc(id, t)
                }
                Ok(None) => rpc_error(id, -32001, "Unknown task"),
                Err(e) => internal(e),
            }
        }
        Some("message/send" | "message/stream" | "SendMessage" | "SendStreamingMessage") => {
            if matches!(
                args["skill"].as_str(),
                Some("cost-analysis" | "health-report")
            ) && (policy.is_some() || !auth::valid(&app, &headers))
            {
                return rpc_error(id, -32603, "Skill execution failed");
            }
            execution::start(
                app,
                id,
                args,
                policy.map(|p| p.0),
                matches!(
                    req["method"].as_str(),
                    Some("message/stream" | "SendStreamingMessage")
                ),
                req["method"] == "SendMessage",
            )
            .await
        }
        _ => rpc_error(id, -32601, "Method not found"),
    }
}

pub type Streams = Mutex<BTreeMap<Uuid, SseClient>>;
async fn open_stream(State(app): State<App>, headers: axum::http::HeaderMap) -> Response {
    use axum::response::{
        Sse,
        sse::{Event, KeepAlive},
    };
    if let Err(r) = transport(&app, "sse").await {
        return r;
    }
    if headers.contains_key("mcp-session-id") {
        return session_stream(&app, &headers, "sse").await;
    }
    let id = Uuid::new_v4();
    let (send, mut receive) = tokio::sync::mpsc::channel::<String>(16);
    {
        let mut clients = app.server.as_ref().unwrap().streams.lock().await;
        clients.retain(|_, c| !c.tx.is_closed());
        if clients.len() >= 64 {
            return error(StatusCode::TOO_MANY_REQUESTS, "Too many MCP streams");
        }
        clients.insert(
            id,
            SseClient {
                started: chrono::Utc::now().timestamp_millis(),
                tx: send,
            },
        );
    }
    let mut stop = app.server.as_ref().unwrap().shutdown.subscribe();
    let events = async_stream::stream! {
        yield Ok::<Event,std::convert::Infallible>(Event::default().event("endpoint").data(format!("/api/mcp/sse?sessionId={id}")));
        while let Ok(Some(data))=tokio::select!{
                data=tokio::time::timeout(Duration::from_secs(900),receive.recv())=>data,
                _=stop.changed()=>Ok(None)
            }{
            yield Ok(Event::default().event("message").data(data));
        }
    };
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn send_stream(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    if !q.contains_key("sessionId")
        && (request["method"] == "initialize" || headers.contains_key("mcp-session-id"))
    {
        return rpc_session(app, headers, request, "sse").await;
    }
    let snapshot = match transport(&app, "sse").await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(id) = q.get("sessionId").and_then(|s| Uuid::parse_str(s).ok()) else {
        return bad("Missing MCP sessionId");
    };
    let sender = app
        .server
        .as_ref()
        .unwrap()
        .streams
        .lock()
        .await
        .get(&id)
        .map(|c| c.tx.clone());
    let Some(sender) = sender.filter(|s| !s.is_closed()) else {
        return admin::missing();
    };
    let response = dispatch(app, request, snapshot).await;
    if response.status() != StatusCode::OK {
        return response;
    }
    let Ok(bytes) = to_bytes(response.into_body(), 4 * 1024 * 1024).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "MCP response too large");
    };
    if sender
        .try_send(String::from_utf8_lossy(&bytes).into_owned())
        .is_err()
    {
        return error(StatusCode::TOO_MANY_REQUESTS, "MCP channel unavailable");
    }
    StatusCode::ACCEPTED.into_response()
}

// Agent registration records metadata only. Never invoke user-supplied version commands.
fn acp(
    db: &Connection,
    method: Method,
    q: &BTreeMap<String, String>,
    body: &[u8],
    statuses: Value,
) -> Result<Response> {
    let mut agents = statuses
        .as_object()
        .unwrap()
        .values()
        .cloned()
        .collect::<Vec<_>>();
    let built = agents.len();
    let mut custom = dashboard::values(db, "settings")?
        .remove("customAgents")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut result = json!({});
    if method == Method::DELETE {
        let Some(id) = q.get("id") else {
            return Ok(bad("Missing agent id"));
        };
        let n = custom.len();
        custom.retain(|m| m["id"] != *id);
        if custom.len() == n {
            return Ok(admin::missing());
        }
        result["removed"] = json!(id);
    } else if method == Method::POST {
        let v: Value = serde_json::from_slice(body).unwrap_or_default();
        if v["action"] == "refresh" {
            result["refreshed"] = true.into();
        } else {
            if ["id", "name", "binary", "versionCommand"].iter().any(|k| {
                !v[k]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty() && s.len() <= 512)
            }) {
                return Ok(bad("Expected id, name, binary and versionCommand"));
            }
            let id: String = v["id"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            if statuses.get(&id).is_some() || custom.iter().any(|a| a["id"] == id) {
                return Ok(error(StatusCode::CONFLICT, "Duplicate agent"));
            }
            let binary = v["binary"].as_str().unwrap();
            if !config::valid_name(binary) {
                return Ok(bad("Expected executable name"));
            }
            let item = json!({"id":id,"binary":binary,"versionCommand":v["versionCommand"],"name":v["name"],"providerAlias":v["providerAlias"].as_str().unwrap_or(&id),"protocol":if v["protocol"]=="http"{"http"}else{"stdio"},"spawnArgs":v["spawnArgs"].as_array().cloned().unwrap_or_default()});
            result["added"] = item.clone();
            custom.push(item);
        }
    }
    if result.get("added").is_some() || result.get("removed").is_some() {
        native::put(db, "settings", "customAgents", &json!(custom))?;
    }
    for item in &custom {
        if let (Some(id), Some(bin)) = (item["id"].as_str(), item["binary"].as_str())
            && config::valid_name(bin)
        {
            let mut agent = runtime(id, bin);
            agent
                .as_object_mut()
                .unwrap()
                .extend(item.as_object().unwrap().clone());
            agent["isCustom"] = true.into();
            agents.push(agent);
        }
    }
    let total = agents.len();
    let installed = agents.iter().filter(|a| a["installed"] == true).count();
    if method == Method::GET {
        result["summary"] = json!({"total":total,"installed":installed,"notFound":total-installed,"builtIn":built,"custom":total-built});
    }
    result["agents"] = json!(agents);
    Ok(Json(result).into_response())
}

#[test]
fn task_ttl() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE a2a_task_events(id INTEGER PRIMARY KEY,task_id TEXT,event_type TEXT,created_at TEXT,data_json TEXT);
    CREATE TABLE a2a_tasks(id TEXT,state TEXT,expires_at TEXT,updated_at TEXT,completed_at TEXT);
    INSERT INTO a2a_tasks VALUES('a','working',datetime('now','-2 minutes'),datetime('now','-20 minutes'),NULL),
    ('b','completed',datetime('now','-12 minutes'),datetime('now','-11 minutes'),NULL),
    ('c','working',datetime('now','+4 minutes'),datetime('now'),NULL),
    ('legacy','completed',NULL,datetime('now','-1 hour'),NULL);")?;
    expire_tasks(&db)?;
    for (id, want) in [("a", "failed"), ("c", "working"), ("legacy", "completed")] {
        assert_eq!(
            db.query_row("SELECT state FROM a2a_tasks WHERE id=?", [id], |r| r
                .get::<_, String>(0))?,
            want
        )
    }
    assert!(task(&db, "b", false)?.is_none());
    db.execute(
        "INSERT INTO a2a_tasks VALUES('old','canceled',NULL,datetime('now'),NULL)",
        [],
    )?;
    assert_eq!(task(&db, "old", false)?.unwrap()["state"], "cancelled");
    assert_eq!(task(&db, "c", true)?.unwrap()["state"], "cancelled");
    let stats = task_stats(&db, 0)?;
    assert_eq!(
        stats["counts"],
        json!({"submitted":0,"working":0,"completed":1,"failed":1,"cancelled":2})
    );
    assert!(stats["lastTaskAt"].is_string());
    Ok(())
}
