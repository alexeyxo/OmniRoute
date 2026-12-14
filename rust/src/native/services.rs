//! Process supervision for the embedded service panel. Only children launched
//! by this server have a handle we may signal. Never trust a saved PID.
mod install;
mod launch;
pub(super) mod local;
mod logs;
mod panel;
mod tunnels;
use super::*;
use axum::http::{HeaderMap, Uri};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use launch::{SERVICES, Spec};
use tokio::{process::Child, sync::Mutex};
#[derive(Default)]
pub(crate) struct Registry {
    slots: [Mutex<Slot>; 8],
    tunnels: Mutex<tunnels::StateData>,
    local: [Mutex<Slot>; 3],
}
#[derive(Default)]
struct Slot {
    child: Option<Child>,
    started: Option<String>,
    error: Option<String>,
    seen: bool,
    healthy: bool,
    logs: Arc<logs::Logs>,
}
pub(super) fn routes() -> Router<App> {
    let mut r = panel::routes()
        .merge(local::routes())
        .merge(tunnels::routes())
        .route("/api/services/{name}/logs", get(logs::stream));
    for (i, spec) in SERVICES.iter().enumerate() {
        for update in [true, false] {
            let op = if update { "update" } else { "install" };
            r = r.route(
                &format!("/api/services/{}/{op}", spec.id),
                post(
                    move |State(app): State<App>, h: HeaderMap, b: axum::body::Bytes| {
                        install::handle(app, i, update, h, b)
                    },
                ),
            );
        }
        for action in ["start", "stop", "restart", "status", "rotate-key"] {
            if action == "rotate-key" && i != 0 {
                continue;
            }
            let handler = move |State(app): State<App>, headers: HeaderMap, uri: Uri| {
                handle(app, i, action, headers, uri)
            };
            r = r.route(
                &format!("/api/services/{}/{action}", spec.id),
                if action == "status" {
                    get(handler)
                } else {
                    post(handler)
                },
            );
        }
    }
    r.route_layer(axum::middleware::from_fn(direct_local))
}
fn service_error(status: StatusCode, message: &str) -> Response {
    let kind = match status {
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::CONFLICT => "conflict",
        StatusCode::SERVICE_UNAVAILABLE => "server_error",
        _ => "invalid_request",
    };
    (status,Json(json!({"error":{"message":message,"type":kind},"requestId":uuid::Uuid::new_v4().to_string()}))).into_response()
}
fn denied() -> Response {
    service_error(StatusCode::UNAUTHORIZED, "Administrator session required")
}
fn mask(key: &str) -> String {
    let prefix = key
        .find(['_', '-'])
        .filter(|&i| i > 0 && key[..i].bytes().all(|b| b.is_ascii_alphanumeric()))
        .map_or("", |i| &key[..=i]);
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{prefix}••••••••{tail}")
}
async fn secret(app: &App, spec: &'static Spec, rotate: bool) -> Result<String> {
    if spec.prefix.is_empty() {
        return Ok(String::new());
    }
    let crypt = app.shared.clone().unwrap();
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            if !rotate {
                let saved = tx
                    .query_row(
                        "SELECT api_key FROM version_manager WHERE tool=?",
                        [spec.id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(value) = saved.filter(|s| !s.is_empty()) {
                    let key = crypt.decode(value)?;
                    ensure!(!key.is_empty(), "Invalid service key");
                    return Ok(key);
                }
            }
            let key = format!(
                "{}_{}",
                spec.prefix,
                URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
            );
            tx.execute(
                "INSERT INTO version_manager(tool,api_key) VALUES(?,?)
             ON CONFLICT(tool) DO UPDATE SET api_key=excluded.api_key,updated_at=datetime('now')",
                params![spec.id, crypt.encode(&key)?],
            )?;
            tx.commit()?;
            Ok(key)
        })
        .await
}
async fn probe(client: &reqwest::Client, spec: &Spec) -> bool {
    let url = format!("http://127.0.0.1:{}{}", spec.port(), spec.health);
    client
        .get(url)
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}
impl Slot {
    fn running(&self) -> bool {
        self.child.is_some()
    }
    fn reap(&mut self) -> Result<()> {
        if let Some(c) = &mut self.child
            && let Some(exit) = c.try_wait()?
        {
            self.child = None;
            self.started = None;
            self.error = Some(format!("Service exited with {exit}"));
        }
        Ok(())
    }
    async fn stop(&mut self) -> Result<()> {
        if let Some(mut child) = self.child.take()
            && child.try_wait()?.is_none()
        {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // The unreaped child handle owns this PID until wait/try_wait completes.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
            #[cfg(not(unix))]
            child.start_kill()?;
            if tokio::time::timeout(Duration::from_secs(15), child.wait())
                .await
                .is_err()
            {
                child.kill().await?;
            }
        }
        self.started = None;
        self.error = None;
        Ok(())
    }
    async fn start(&mut self, app: &App, i: usize, spec: &'static Spec) -> Result<()> {
        if self.running() {
            return Ok(());
        }
        ensure!(
            tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, spec.port()))
                .await
                .is_err(),
            "Service port in use"
        );
        let key = secret(app, spec, false).await?;
        let data = app.server.as_ref().unwrap().data.clone();
        let token = key.clone();
        let mut cmd =
            tokio::task::spawn_blocking(move || launch::command(&data, spec, &token)).await??;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?;
        let mut child = cmd.spawn()?;
        self.logs
            .watch(child.stdout.take().unwrap(), "stdout", &key);
        self.logs
            .watch(child.stderr.take().unwrap(), "stderr", &key);
        // Wait for an actual HTTP response from the child before publishing
        // a running status. No credentials are sent with a health check.
        let interval = Duration::from_secs(match spec.id {
            "9router" => 2,
            "openwa" => 60,
            _ => 5,
        });
        let deadline = tokio::time::Instant::now() + interval * 3;
        let started = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        loop {
            ensure!(child.try_wait()?.is_none(), "Child exited during startup");
            if probe(&client, spec).await {
                break;
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "Health probe failed"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.healthy = true;
        // Reap even when no dashboard is polling. A restart invalidates this
        // watcher, and its weak reference cannot keep the server alive.
        let owner = Arc::downgrade(app);
        let pid = child.id();
        tokio::spawn(async move {
            let mut last_check = tokio::time::Instant::now();
            let mut failures = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(app) = owner.upgrade() else { break };
                let mut slot = app.server.as_ref().unwrap().services.slots[i].lock().await;
                if slot.child.as_ref().and_then(Child::id) != pid {
                    break;
                }
                if slot.reap().is_err() {
                    break;
                }
                if !slot.running() {
                    let _ = slot.persist(&app, spec).await;
                    break;
                }
                if last_check.elapsed() >= interval {
                    drop(slot);
                    last_check = tokio::time::Instant::now();
                    if probe(&client, spec).await {
                        failures = 0;
                    } else {
                        failures += 1;
                    }
                    if failures >= 3 {
                        let mut slot = app.server.as_ref().unwrap().services.slots[i].lock().await;
                        if slot.child.as_ref().and_then(Child::id) == pid {
                            let _ = slot.stop().await;
                            slot.error = Some(format!(
                                "Health probe failed for {} (port {})",
                                spec.id,
                                spec.port()
                            ));
                            let _ = slot.persist(&app, spec).await;
                        }
                        break;
                    }
                }
            }
        });
        self.child = Some(child);
        self.started = Some(started);
        self.error = None;
        self.seen = true;
        Ok(())
    }
    fn view(&self, spec: &Spec) -> Value {
        let state = if self.running() {
            "running"
        } else if self.error.is_some() {
            "error"
        } else {
            "stopped"
        };
        json!({
            "tool":spec.id, "state":state, "port":spec.port(),
            "pid":self.child.as_ref().and_then(Child::id),
            "startedAt":self.started, "health":if self.healthy && self.running() {"healthy"}else{"unknown"}, "lastError":self.error, "adopted":false
        })
    }
    async fn persist(&self, app: &App, spec: &'static Spec) -> Result<()> {
        let v = self.view(spec);
        app.store
            .run(move |db| {
                db.execute(
                    "UPDATE version_manager SET status=?,pid=?,health_status=?,error_message=?,
                 updated_at=datetime('now') WHERE tool=?",
                    params![
                        v["state"].as_str(),
                        v["pid"].as_i64(),
                        v["health"].as_str(),
                        v["lastError"].as_str(),
                        spec.id
                    ],
                )?;
                Ok(())
            })
            .await
    }
}
// Both HTTP interfaces own the same installation and supervisor slot.
pub(crate) async fn version_manager(
    app: App,
    data: &Value,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response> {
    let action = uri.path().rsplit('/').next().unwrap();
    let i = SERVICES
        .iter()
        .position(|s| s.id == "cliproxy")
        .expect("CLIProxyAPI service");
    let spec = &SERVICES[i];
    match action {
        "check-update" => {
            let current = app
                .store
                .run(move |db| {
                    Ok(db
                        .query_row(
                            "SELECT installed_version FROM version_manager WHERE tool=?",
                            [spec.id],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .optional()?
                        .flatten())
                })
                .await?;
            let latest = install::latest(spec, &app.server.as_ref().unwrap().data)
                .await
                .ok();
            let changed = current.is_some() && latest.is_some() && current != latest;
            Ok(
                Json(json!({"current":current,"latest":latest,"updateAvailable":changed}))
                    .into_response(),
            )
        }
        "install" => {
            let version = data["version"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or("latest")
                .trim_start_matches('v')
                .to_owned();
            let mut result =
                tokio::spawn(async move { install::run(&app, i, false, &version).await }).await??;
            result.as_object_mut().unwrap().remove("ok");
            result["success"] = json!(true);
            Ok(Json(result).into_response())
        }
        _ => Ok(handle(app, i, action, headers, uri.clone()).await),
    }
}
async fn handle(app: App, i: usize, action: &str, h: HeaderMap, uri: Uri) -> Response {
    let legacy = uri.path().starts_with("/api/version-manager/");
    if !auth::valid(&app, &h) {
        return denied();
    }
    let server = app.server.as_ref().unwrap();
    let spec = &SERVICES[i];
    let mut slot = server.services.slots[i].lock().await;
    let had_child = slot.running();
    if let Err(e) = slot.reap() {
        return internal(e);
    }
    if had_child
        && !slot.running()
        && let Err(e) = slot.persist(&app, spec).await
    {
        return internal(e);
    }
    let row = match app.store.run(move |db| {
        let sql = "SELECT status,port,installed_version,current_version,error_message,
                   auto_start,provider_expose,auto_restart_adopted FROM version_manager WHERE tool=?";
        Ok(native::rows(db,sql,[spec.id])?.pop().unwrap_or_default())
    }).await {
        Ok(row) => row,
        Err(e) => return internal(e),
    };
    let installed = !row.is_null() && row["status"] != "not_installed";
    if action == "status" {
        let mut v = slot.view(spec);
        if !slot.seen {
            let saved = row["status"].as_str().unwrap_or("unknown");
            v["state"] = if matches!(saved, "running" | "starting" | "stopping") {
                "stopped"
            } else {
                saved
            }
            .into();
            if row["port"].is_number() {
                v["port"] = row["port"].clone()
            }
            v["lastError"] = row["errorMessage"].clone();
        }
        let dir = server.data.clone();
        let version = tokio::task::spawn_blocking(move || spec.version(&dir))
            .await
            .ok()
            .flatten();
        v["installedVersion"] = version
            .map(Value::from)
            .unwrap_or_else(|| row["installedVersion"].clone());
        v["latestVersion"] = if spec.id == "singbox" {
            json!("1.14.1")
        } else {
            row["currentVersion"].clone()
        };
        v["updateAvailable"] = (v["installedVersion"].is_string()
            && v["latestVersion"].is_string()
            && v["installedVersion"] != v["latestVersion"])
            .into();
        v["autoStart"] = (row["autoStart"] == 1).into();
        v["autoRestartAdopted"] = (row["autoRestartAdopted"] == 1).into();
        if matches!(spec.id, "9router" | "cliproxy") {
            v["providerExpose"] = (row["providerExpose"] == 1).into()
        }
        if spec.id == "9router" {
            let key = if installed {
                secret(&app, spec, false).await.ok()
            } else {
                None
            };
            v["apiKeyMasked"] = json!(key.as_deref().map(mask));
            if url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                .any(|(k, v)| k == "reveal" && v == "key")
            {
                if !h.get("x-reveal-confirm").is_some_and(|x| x == "yes") {
                    return service_error(
                        StatusCode::FORBIDDEN,
                        "Missing confirmation header. Send X-Reveal-Confirm: yes to reveal the key.",
                    );
                }
                let Some(key) = key else {
                    return service_error(StatusCode::NOT_FOUND, "No API key found for 9router.");
                };
                if let Err(e)=app.store.run(|db|{db.execute("INSERT INTO native_audit(method,path,status,elapsed) VALUES('GET','/api/services/9router/status?reveal=key',200,0)",[])?;Ok(())}).await{return internal(e)}
                v["apiKeyPlain"] = key.into();
            }
        }
        return Json(v).into_response();
    }
    let rotate = action == "rotate-key";
    if rotate {
        if let Err(e) = secret(&app, spec, true).await {
            return internal(e);
        }
        if !slot.running() {
            return Json(json!({"keyRotated":true,"restarted":false})).into_response();
        }
    }
    if action == "stop" && !slot.seen {
        if matches!(spec.id, "cliproxy" | "bifrost")
            && let Err(e) = slot.persist(&app, spec).await
        {
            return internal(e);
        }
        if legacy {
            return Json(json!({"success":true})).into_response();
        }
        return Json(json!({"tool":spec.id,"state":"stopped"})).into_response();
    }
    if action != "stop" && !installed {
        if legacy {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error":"CLIProxyAPI is not installed."})),
            )
                .into_response();
        }
        return service_error(
            StatusCode::CONFLICT,
            &format!("{} não está instalado.", spec.title),
        );
    }
    if action != "start"
        && let Err(e) = slot.stop().await
    {
        return internal(e);
    }
    if action != "stop" && slot.start(&app, i, spec).await.is_err() {
        slot.error = Some(format!("Could not start {}", spec.title));
        slot.seen = true;
        let _ = slot.persist(&app, spec).await;
        return service_error(
            StatusCode::SERVICE_UNAVAILABLE,
            slot.error.as_deref().unwrap(),
        );
    }
    if let Err(e) = slot.persist(&app, spec).await {
        return internal(e);
    }
    if rotate {
        return Json(json!({"keyRotated":true,"restarted":true})).into_response();
    }
    if legacy {
        let reply = if action == "stop" {
            json!({"success":true})
        } else {
            json!({"success":true,"pid":slot.child.as_ref().and_then(Child::id),"port":spec.port()})
        };
        return Json(reply).into_response();
    }
    Json(slot.view(spec)).into_response()
}
