// Newline-delimited JSON-RPC for local clients. No HTTP listener or background
// provider jobs are started by this process. Standard output is protocol only.
use super::*;
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use tokio::{fs, io::AsyncWriteExt};
pub fn path(data: &Path) -> PathBuf {
    data.join("runtime/mcp-heartbeat.json")
}

#[cfg(unix)]
pub(crate) fn alive(pid: i32) -> bool {
    // Signal zero only checks existence. Never pass a group or broadcast PID.
    pid > 0 && unsafe { libc::kill(pid, 0) == 0 }
}
#[cfg(not(unix))]
pub(crate) fn alive(pid: i32) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!(",\"{pid}\",")))
}
pub fn online(h: &Value) -> bool {
    h["pidAlive"] == true && h["heartbeatAgeMs"].as_u64().is_some_and(|age| age <= 15000)
}
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    pid: i32,
    started_at: DateTime<Utc>,
    last_heartbeat_at: DateTime<Utc>,
    version: String,
    transport: String,
    scopes_enforced: bool,
    allowed_scopes: Vec<String>,
    tool_count: usize,
}
pub async fn read(data: &Path) -> Value {
    let file = path(data);
    if !fs::symlink_metadata(&file)
        .await
        .is_ok_and(|m| m.is_file() && m.len() <= 16384)
    {
        return Value::Null;
    }
    let Ok(raw) = fs::read(file).await else {
        return Value::Null;
    };
    let Ok(h) = serde_json::from_slice::<Record>(&raw) else {
        return Value::Null;
    };
    if h.transport != "stdio" || h.pid <= 0 {
        return Value::Null;
    }
    let now = Utc::now();
    let mut v = json!(h);
    v["pidAlive"] = json!(alive(h.pid));
    v["uptimeMs"] = json!((now - h.started_at).num_milliseconds().max(0));
    v["heartbeatAgeMs"] = json!((now - h.last_heartbeat_at).num_milliseconds().max(0));
    v
}
async fn tick(data: &Path, started: DateTime<Utc>) -> Result<()> {
    let file = path(data);
    fs::create_dir_all(data.join("runtime")).await?;
    let tmp = file.with_extension(uuid::Uuid::new_v4().to_string());
    let rec = Record {
        pid: std::process::id() as i32,
        started_at: started,
        last_heartbeat_at: Utc::now(),
        version: env!("CARGO_PKG_VERSION").into(),
        transport: "stdio".into(),
        scopes_enforced: true,
        allowed_scopes: mcp::scopes(),
        tool_count: mcp::tools().len(),
    };
    fs::write(&tmp, serde_json::to_vec(&rec)?).await?;
    fs::rename(tmp, file).await?;
    Ok(())
}
fn enabled(settings: &std::collections::BTreeMap<String, Value>) -> bool {
    settings.get("mcpEnabled") == Some(&Value::Bool(true))
        && settings.get("mcpTransport").is_none_or(|v| v == "stdio")
}
fn fault(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
async fn reply(app: &App, raw: &[u8]) -> Result<Option<Value>> {
    let Ok(v) = serde_json::from_slice::<Value>(raw) else {
        return Ok(Some(fault(&Value::Null, -32700, "Parse error")));
    };
    if v["jsonrpc"] != "2.0"
        || !v["method"].is_string()
        || !(v["id"].is_null() || v["id"].is_string() || v["id"].is_number())
    {
        return Ok(Some(fault(&Value::Null, -32600, "Invalid Request")));
    }
    if v.get("id").is_none() {
        return Ok(None);
    }
    let snapshot = app.current().await?;
    ensure!(enabled(&snapshot.settings), "MCP stdio disabled");
    let id = v["id"].clone();
    if v["method"] == "notifications/initialized" {
        return Ok(None);
    }
    // The local stdio process has no HTTP headers. Match chat's environment
    // principal for CCR only, leaving discovery and other tools unchanged.
    let caller = (v["method"] == "tools/call"
        && v["params"]["name"]
            .as_str()
            .is_some_and(|s| s.starts_with("omniroute_ccr_"))
        && ["OMNIROUTE_API_KEY", "ROUTER_API_KEY"]
            .iter()
            .any(|key| std::env::var(key).is_ok_and(|v| !v.is_empty())))
    .then(mcp::Caller::master);
    let response = agents::execute_scoped(app.clone(), v, snapshot, caller.as_ref()).await;
    if !response.status().is_success() {
        return Ok(Some(fault(&id, -32603, "Internal error")));
    }
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024).await?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}
pub async fn serve(data: &Path) -> Result<()> {
    ensure!(
        data.join("storage.sqlite").is_file(),
        "Enable MCP stdio in the dashboard first"
    );
    let server = bootstrap::init(data, 0)?;
    let app = build_state(
        None,
        None,
        Some(data.join("storage.sqlite").to_string_lossy().into_owned()),
        Some(server.storage.clone()),
        Some(server),
    )?;
    ensure!(
        enabled(&app.current().await?.settings),
        "MCP stdio disabled"
    );
    let started = Utc::now();
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.tick().await;
    tick(data, started).await?;
    // A separate thread keeps blocking stdin from delaying shutdown if MCP
    // is disabled in the dashboard while a client holds its pipe open.
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    std::thread::spawn(move || {
        use std::io::{BufRead, Read};
        let mut input = std::io::stdin().lock();
        loop {
            let mut buf = Vec::new();
            match (&mut input).take(1_048_577).read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.blocking_send(buf).is_err() || n > 1_048_576 {
                        break;
                    }
                }
            }
        }
    });
    let mut output = tokio::io::stdout();
    loop {
        let buf = tokio::select! {
            value=rx.recv()=>match value{Some(v)=>v,None=>break},
            _=interval.tick()=>{
                if !enabled(&app.current().await?.settings){return Ok(())}
                tick(data,started).await?;
                continue
            }
        };
        ensure!(buf.len() <= 1_048_576, "MCP line too large");
        if let Some(mut line) = reply(&app, &buf).await?.map(|r| r.to_string()) {
            line.push('\n');
            output.write_all(line.as_bytes()).await?;
            output.flush().await?;
        }
    }
    Ok(())
}
