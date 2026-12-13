use super::*;
use axum::http::HeaderMap;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;

// The handler name is data from SQLite, never an executable or host path.
fn file(dir: &Path, owner: &str, input: &Value, write: bool) -> Result<Value> {
    let path = input["path"].as_str().unwrap_or_default();
    ensure!(
        config::valid_name(path) && !path.starts_with('.'),
        "Expected a file name"
    );
    let base = dir.join("skill-files");
    let root = base.join(hex::encode(Sha256::digest(owner.as_bytes())));
    for d in [&base, &root] {
        if !d.exists() {
            std::fs::create_dir(d)?;
        }
        ensure!(
            std::fs::symlink_metadata(d)?.is_dir(),
            "Not a personal directory"
        );
    }
    let target = root.join(path);
    if write {
        use std::io::Write;
        let content = input["content"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Missing content"))?;
        ensure!(content.len() <= 1024 * 1024, "File too large");
        let mut opts = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.write(true)
            .create_new(true)
            .open(&target)?
            .write_all(content.as_bytes())?;
        Ok(json!({"success":true,"path":path,"bytesWritten":content.len(),"context":owner}))
    } else {
        let meta = std::fs::symlink_metadata(&target)?;
        ensure!(meta.is_file() && meta.len() <= 1024 * 1024, "Invalid file");
        let content = std::fs::read_to_string(target)?;
        Ok(json!({"success":true,"path":path,"content":content,"context":owner}))
    }
}

pub async fn execute(
    State(app): State<App>,
    headers: HeaderMap,
    Json(data): Json<Value>,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Sign in to run skills");
    }
    run(app, data).await
}
pub(crate) async fn run(app: App, data: Value) -> Response {
    let (Some(name), Some(owner)) = (
        data["skillName"].as_str().filter(|s| !s.is_empty()),
        data["apiKeyId"].as_str().filter(|s| !s.is_empty()),
    ) else {
        let issues = validation::string_issues(&data, &["skillName", "apiKeyId"]);
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message":"Invalid request","details":issues})),
        )
            .into_response();
    };
    let input = data.get("input").cloned().unwrap_or(json!({}));
    if !input.is_object() {
        return bad("Expected input object");
    }
    let session = data["sessionId"].as_str().map(str::to_owned);
    let id = Uuid::new_v4().to_string();
    let start = std::time::Instant::now();
    let secrets = app.shared.clone().unwrap();
    let begin = {
        let (owner, name, session, id, input) = (
            owner.to_string(),
            name.to_string(),
            session.clone(),
            id.clone(),
            input.clone(),
        );
        move |db: &rusqlite::Connection| -> Result<std::result::Result<_, StatusCode>> {
            if dashboard::values(db, "settings")?.get("skillsEnabled") != Some(&json!(true)) {
                return Ok(Err(StatusCode::SERVICE_UNAVAILABLE));
            }
            let item=db.query_row("SELECT s.id,s.handler,s.enabled,k.key FROM skills s JOIN api_keys k ON k.id=s.api_key_id WHERE s.name=? AND s.api_key_id=? AND k.is_active=1 ORDER BY s.updated_at DESC LIMIT 1",params![name,owner],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,bool>(2)?,r.get::<_,String>(3)?))).optional()?;
            let Some((skill, handler, enabled, token)) = item else {
                return Ok(Err(StatusCode::NOT_FOUND));
            };
            if !enabled {
                return Ok(Err(StatusCode::SERVICE_UNAVAILABLE));
            }
            if !matches!(handler.as_str(), "web_search" | "file_read" | "file_write") {
                return Ok(Err(StatusCode::NOT_IMPLEMENTED));
            }
            let policy = match keys::authorize(db, secrets.decode(token)?, session.clone(), true)? {
                Ok(p) => p,
                Err(status) => return Ok(Err(status)),
            };
            if !policy.no_log {
                db.execute("INSERT INTO skill_executions (id,skill_id,api_key_id,session_id,input,status) VALUES(?,?,?,?,?,'running')",params![id,skill,owner,session,input.to_string()])?;
            }
            Ok(Ok((skill, handler, policy)))
        }
    };
    let (skill, handler, policy) = match app.store.run(begin).await {
        Ok(Ok(t)) => t,
        Ok(Err(code)) => return error(code, "Skill unavailable for this key"),
        Err(e) => return internal(e),
    };
    let private = policy.no_log;
    let run = async {
        if handler == "web_search" {
            let response = search::search(
                State(app.clone()),
                Some(axum::Extension(policy)),
                Json(input.clone()),
            )
            .await;
            let bytes = axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024).await?;
            let output: Value = serde_json::from_slice(&bytes)?;
            ensure!(output.get("error").is_none(), "Search failed");
            Ok(output)
        } else {
            let dir = app.server.as_ref().unwrap().data.clone();
            let input = input.clone();
            let owner = owner.to_string();
            tokio::task::spawn_blocking(move || file(&dir, &owner, &input, handler == "file_write"))
                .await?
        }
    };
    let (status, output, message) = match tokio::time::timeout(Duration::from_secs(30), run).await {
        Ok(Ok(v)) => ("success", v, None),
        Ok(Err(e)) => ("error", Value::Null, Some(e.to_string())),
        Err(_) => ("timeout", Value::Null, Some("Timeout".to_string())),
    };
    let ms = start.elapsed().as_millis() as u64;
    if !private {
        let (id, message, output) = (id.clone(), message.clone(), output.to_string());
        if let Err(e)=app.store.run(move|db|{
            db.execute("UPDATE skill_executions SET status=?,output=?,error_message=?,duration_ms=? WHERE id=?",params![status,output,message,ms,id])?;
            Ok(())
        }).await{return internal(e)}
    }
    Json(json!({"execution":{"id":id,"skillId":skill,"apiKeyId":owner,"sessionId":session,"status":status,"input":input,"output":output,"durationMs":ms,"errorMessage":message,"createdAt":chrono::Utc::now()}})).into_response()
}
