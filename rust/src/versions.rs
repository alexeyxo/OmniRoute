// Only manage a child we started. Never signal a PID or execute a path from imported SQLite.
use super::*;
use axum::{extract::Query, http::HeaderMap};
use rusqlite::params;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::Read, path::PathBuf, process::Stdio};
const TOOL: &str = "cliproxyapi";
const REPO: &str = "router-for-me/CLIProxyAPI";
pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/version-manager/check-update", get(handle))
        .route("/api/version-manager/install", post(handle))
        .route("/api/version-manager/start", post(handle))
        .route("/api/version-manager/restart", post(handle))
        .route("/api/version-manager/stop", post(handle))
}
fn version(s: &str) -> bool {
    let s = s.strip_prefix('v').unwrap_or(s);
    !s.is_empty()
        && s.len() < 64
        && s.starts_with(|c: char| c.is_ascii_digit())
        && !s.contains("..")
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
}
pub(crate) async fn download(url: String, limit: usize) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .user_agent("OmniRoute")
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 4
                && attempt.url().scheme() == "https"
                && matches!(
                    attempt.url().host_str(),
                    Some(
                        "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()?;
    let mut res = client
        .get(crate::endpoint(&url))
        .send()
        .await?
        .error_for_status()?;
    ensure!(res.status().is_success(), "Unexpected GitHub redirect");
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= limit, "Release too large");
        bytes.extend_from_slice(&chunk)
    }
    Ok(bytes)
}
pub(crate) fn unpack(bytes: Vec<u8>, digest: &str, names: &[&str]) -> Result<Vec<u8>> {
    ensure!(
        hex::encode(Sha256::digest(&bytes)) == digest,
        "Release checksum mismatch"
    );
    let decoder = flate2::read::GzDecoder::new(bytes.as_slice()).take(256 * 1024 * 1024);
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type().is_file()
            && entry
                .path()?
                .file_name()
                .and_then(|x| x.to_str())
                .is_some_and(|n| names.contains(&n))
        {
            ensure!(
                entry.size() > 0 && entry.size() <= 150 * 1024 * 1024,
                "Invalid binary size"
            );
            let mut binary = vec![];
            entry.read_to_end(&mut binary)?;
            ensure!(binary.len() as u64 == entry.size(), "Truncated release");
            return Ok(binary);
        }
    }
    anyhow::bail!("Missing binary")
}
pub(crate) async fn install(dir: PathBuf, ver: &str) -> Result<PathBuf> {
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        _ => anyhow::bail!("Unsupported architecture"),
    };
    let platform = match env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        _ => anyhow::bail!("Unsupported platform"),
    };
    let name = format!("CLIProxyAPI_{ver}_{platform}_{arch}.tar.gz");
    let root = format!("https://github.com/{REPO}/releases/download/v{ver}");
    let sums = String::from_utf8(download(format!("{root}/checksums.txt"), 512 * 1024).await?)?;
    let digest = sums
        .lines()
        .filter_map(|s| s.split_once(char::is_whitespace))
        .find_map(|(sha, file)| {
            (file.trim().trim_start_matches('*') == name).then(|| sha.to_owned())
        })
        .ok_or_else(|| anyhow::anyhow!("Missing checksum"))?;
    let bytes = download(format!("{root}/{name}"), 96 * 1024 * 1024).await?;
    let binary = tokio::task::spawn_blocking(move || {
        unpack(bytes, &digest, &["cli-proxy-api", "CLIProxyAPI"])
    })
    .await??;
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join("cli-proxy-api");
    let temp = dir.join(uuid::Uuid::new_v4().to_string());
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)
        .await?;
    file.write_all(&binary).await?;
    file.sync_all().await?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o700)).await?;
    }
    tokio::fs::rename(temp, &path).await?;
    Ok(path)
}
async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(q): Query<BTreeMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let action = uri.path().rsplit('/').next().unwrap();
    let data: Value = if action == "check-update" {
        json!({"tool":q.get("tool").map_or(TOOL,String::as_str)})
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let issues = validation::string_issues(&data, &["tool"]);
    if !issues.is_empty() {
        return validation::invalid(issues);
    }
    if data["tool"] != TOOL && data["tool"] != "cliproxy" {
        if action == "check-update" {
            let tool = data["tool"].as_str().unwrap_or_default();
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":format!("Unknown tool: {tool}")})),
            )
                .into_response();
        }
        return bad("Unsupported tool");
    }
    if let Some(v) = data.get("version")
        && !v.as_str().is_some_and(|s| s.is_empty() || version(s))
    {
        return bad("Invalid release version");
    }
    match manage(&app, action, &data).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Version manager: {e}");
            error(StatusCode::BAD_GATEWAY, "Tool management failed")
        }
    }
}
async fn health() -> Value {
    let start = std::time::Instant::now();
    let check = async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?;
        let mut reply = client
            .get(crate::endpoint("http://127.0.0.1:8317/v1/models"))
            .bearer_auth("omniroute-internal")
            .send()
            .await?;
        ensure!(
            reply.status().is_success(),
            "HTTP {}",
            reply.status().as_u16()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = reply.chunk().await? {
            ensure!(
                bytes.len() + chunk.len() <= 4 * 1024 * 1024,
                "Health response too large"
            );
            bytes.extend_from_slice(&chunk);
        }
        let response: Value = serde_json::from_slice(&bytes)?;
        Ok::<_, anyhow::Error>(response["data"].as_array().map_or(0, Vec::len))
    }
    .await;
    json!({"healthy":check.is_ok(),"latency":start.elapsed().as_millis() as u64,"modelCount":check.as_ref().copied().unwrap_or(0),"error":check.err().map(|e|e.to_string())})
}
async fn manage(app: &App, action: &str, data: &Value) -> Result<Response> {
    let state = app.server.as_ref().unwrap();
    let dir = state.data.join(TOOL);
    let mut running = state.managed.lock().await;
    if let Some(child) = running.as_mut()
        && child.try_wait()?.is_some()
    {
        *running = None
    }
    if matches!(action, "install" | "check-update") {
        let ver = if let Some(v) = data["version"].as_str().filter(|s| !s.is_empty()) {
            v.trim_start_matches('v').to_owned()
        } else {
            let raw = download(
                format!("https://api.github.com/repos/{REPO}/releases/latest"),
                4 * 1024 * 1024,
            )
            .await?;
            let v: Value = serde_json::from_slice(&raw)?;
            let tag = v["tag_name"].as_str().unwrap_or_default();
            ensure!(version(tag), "Invalid release");
            tag.trim_start_matches('v').to_owned()
        };
        if action == "check-update" {
            return app.store.run(move|db|{
                db.execute("INSERT INTO version_manager(tool,current_version,last_update_check) VALUES(?1,?2,datetime('now')) ON CONFLICT(tool) DO UPDATE SET current_version=?2,last_update_check=datetime('now')",params![TOOL,ver])?;
                let current:Option<String>=db.query_row("SELECT installed_version FROM version_manager WHERE tool=?",[TOOL],|r|r.get(0))?;
                Ok(Json(json!({"current":current,"latest":ver,"updateAvailable":current.as_ref()!=Some(&ver)})).into_response())
            }).await;
        }
        if running.is_some() {
            return Ok(error(
                StatusCode::CONFLICT,
                "Stop the tool before installation",
            ));
        }
        let path = install(dir, &ver).await?;
        return app.store.run(move|db|{
            db.execute("INSERT INTO version_manager(tool,installed_version,binary_path,status) VALUES(?1,?2,?3,'installed') ON CONFLICT(tool) DO UPDATE SET installed_version=?2,binary_path=?3,status='installed',pid=NULL",params![TOOL,ver,path.to_string_lossy()])?;
            Ok(Json(json!({"success":true,"installedVersion":ver,"binaryPath":path})).into_response())
        }).await;
    }
    if action != "start"
        && let Some(mut child) = running.take()
    {
        child.kill().await?;
    }
    if action == "stop" {
        app.store
            .run(|db| {
                db.execute(
                    "UPDATE version_manager SET status='stopped',pid=NULL WHERE tool=?",
                    [TOOL],
                )?;
                Ok(())
            })
            .await?;
        return Ok(Json(json!({"success":true})).into_response());
    }
    if running.is_none() {
        let path = dir.join("cli-proxy-api");
        if !path.is_file() || path.is_symlink() {
            return Ok(error(StatusCode::CONFLICT, "Install CLIProxyAPI first"));
        }
        let config = dir.join("config.yaml");
        if !config.exists() {
            tokio::fs::write(&config, "host: 127.0.0.1\nport: 8317\nlog_level: warn\n").await?
        }
        let mut child = tokio::process::Command::new(path.canonicalize()?)
            .arg("-c")
            .arg(config.canonicalize()?)
            .current_dir(&dir)
            .env_clear()
            .env("HOME", dir.canonicalize()?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        tokio::time::sleep(Duration::from_millis(220)).await;
        ensure!(child.try_wait()?.is_none(), "Tool exited at startup");
        *running = Some(child)
    }
    let pid = running.as_ref().and_then(|c| c.id()).unwrap();
    app.store
        .run(move |db| {
            db.execute(
                "UPDATE version_manager SET pid=?,status='running',port=8317 WHERE tool=?",
                params![pid, TOOL],
            )?;
            Ok(())
        })
        .await?;
    let mut result = json!({"success":true,"pid":pid,"port":8317});
    if action == "start" {
        result["health"] = health().await;
    }
    Ok(Json(result).into_response())
}
#[test]
fn validate_release() {
    assert!(!version("../../bad"));
    assert!(version("v1.2.3"));
    assert!(unpack(vec![1, 2], "bad", &["cli-proxy-api"]).is_err());
}
