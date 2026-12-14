//! Local-only launchers. The registry owns child handles and never signals a PID read from disk.
use super::*;
use std::{path::PathBuf, process::Stdio};
use tokio::{
    process::Command,
    time::{Duration, sleep, timeout},
};
pub(super) fn routes() -> Router<App> {
    let mut r = Router::new()
        .route(
            "/api/providers/cursor/agent-availability",
            get(availability),
        )
        .route(
            "/api/providers/devin-cli-agentic/auth-status",
            get(availability),
        );
    for (j, prefix) in ["headroom", "services/opencode-server", "local/redis"]
        .iter()
        .enumerate()
    {
        for action in ["start", "stop", "status"] {
            let f = move |State(app): State<App>, headers: HeaderMap| async move {
                if !auth::valid(&app, &headers) {
                    return denied();
                }
                let mut slot = app.server.as_ref().unwrap().services.local[j].lock().await;
                let res = if j == 2 {
                    redis(action).await
                } else {
                    local(&app, &mut slot, action, j == 0).await
                };
                res.unwrap_or_else(internal)
            };
            r = r.route(
                &format!("/api/{prefix}/{action}"),
                if action == "status" { get(f) } else { post(f) },
            );
        }
    }
    r
}
pub(in crate::native) fn find(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(format!("{name}{}", env::consts::EXE_SUFFIX)))
        .find(|p| {
            let Ok(meta) = p.metadata() else { return false };
            if !meta.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            true
        })
}
pub(in crate::native) fn command(file: PathBuf) -> Command {
    let mut cmd = Command::new(file);
    cmd.kill_on_drop(true).stdin(Stdio::null()).env_clear();
    for k in [
        "PATH",
        "HOME",
        "USER",
        "TMPDIR",
        "TEMP",
        "SystemRoot",
        "XDG_CONFIG_HOME",
        "XDG_RUNTIME_DIR",
        "LANG",
    ] {
        if let Some(v) = env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd
}
pub(super) async fn output(bin: &str, args: &[&str], secs: u64) -> Option<std::process::Output> {
    timeout(
        Duration::from_secs(secs),
        command(find(bin)?).args(args).output(),
    )
    .await
    .ok()?
    .ok()
}
async fn availability(State(app): State<App>, headers: HeaderMap, uri: Uri) -> Response {
    if !auth::valid(&app, &headers) {
        return denied();
    }
    if uri.path().contains("/cursor/") {
        let available = output("cursor-agent", &["status", "--format", "json"], 4)
            .await
            .filter(|x| x.status.success())
            .is_some_and(|x| {
                serde_json::from_slice::<Value>(&x.stdout)
                    .is_ok_and(|s| s["isAuthenticated"] == true)
            });
        Json(json!({"cursorAgentAvailable":available})).into_response()
    } else {
        let state = output("devin", &["auth", "status"], 4)
            .await
            .map(|x| {
                format!(
                    "{} {}",
                    String::from_utf8_lossy(&x.stdout),
                    String::from_utf8_lossy(&x.stderr)
                )
                .to_lowercase()
            })
            .unwrap_or_default();
        Json(json!({"status":if state.contains("not logged in"){"unauthenticated"}else if state.contains("logged in"){"authenticated"}else{"unavailable"}})).into_response()
    }
}
fn json_response(n: StatusCode, v: Value) -> Response {
    (n, Json(v)).into_response()
}
async fn ping(port: u16) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    timeout(Duration::from_millis(400), async move {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        s.write_all(b"*1\r\n$4\r\nPING\r\n").await?;
        let mut buf = [0; 5];
        s.read_exact(&mut buf).await?;
        Ok::<_, std::io::Error>(&buf == b"+PONG" || &buf == b"-NOAU")
    })
    .await
    .is_ok_and(|r| r.unwrap_or(false))
}
async fn redis(action: &str) -> Result<Response> {
    let name =
        env::var("OMNIROUTE_REDIS_CONTAINER_NAME").unwrap_or_else(|_| "omniroute-redis".to_owned());
    if name.starts_with('-')
        || name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Ok(bad("Invalid Redis container name"));
    }
    let port = env::var("OMNIROUTE_REDIS_HOST_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(6379);
    let mut runtime = None;
    for bin in ["podman", "docker"] {
        if output(bin, &["--version"], 3)
            .await
            .is_some_and(|x| x.status.success())
        {
            runtime = Some(bin);
            break;
        }
    }
    if action == "status" {
        let state = if let Some(bin) = runtime {
            output(bin, &["inspect", "--format", "{{.State.Status}}", &name], 4)
                .await
                .filter(|x| x.status.success())
                .map(|x| String::from_utf8_lossy(&x.stdout).trim().to_string())
        } else {
            None
        };
        let url = env::var("REDIS_URL").unwrap_or_default();
        let external = if let Ok(u) = reqwest::Url::parse(&url)
            && matches!(u.host_str(), Some("127.0.0.1" | "localhost"))
        {
            ping(u.port().unwrap_or(6379)).await
        } else {
            false
        };
        let running = state.as_deref() == Some("running");
        return Ok(Json(json!({"runtime":runtime,"name":name,"port":port.to_string(),"exists":state.is_some()||external,"running":running||external,"reachable":external||(running&&ping(port).await),"redisUrlConfigured":!url.is_empty(),"redisUrlReachable":external})).into_response());
    }
    let Some(bin) = runtime else {
        return Ok(json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok":false,"error":"No container runtime (podman or docker) found on PATH"}),
        ));
    };
    let publish = format!("127.0.0.1:{port}:6379");
    let args = if action == "start" {
        vec![
            "run",
            "-d",
            "--name",
            &name,
            "-p",
            &publish,
            "--restart",
            "unless-stopped",
            "docker.io/redis:7-alpine",
        ]
    } else {
        vec!["stop", &name]
    };
    let Some(out) = output(bin, &args, 30).await else {
        return Ok(service_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Redis runtime unavailable",
        ));
    };
    let err = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        if action == "stop"
            && (err.contains("no container with name") || err.contains("No such container"))
        {
            return Ok(json_response(
                StatusCode::NOT_FOUND,
                json!({"ok":false,"runtime":bin,"error":"not running"}),
            ));
        }
        return Ok(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok":false,"runtime":bin,"error":"Redis container command failed"}),
        ));
    }
    let mut v = json!({"ok":true,"runtime":bin,"name":name,"stdout":String::from_utf8_lossy(&out.stdout).trim(),"stderr":err.trim()});
    if action == "start" {
        v["bindHost"] = "127.0.0.1".into();
        v["port"] = port.to_string().into()
    }
    Ok(Json(v).into_response())
}
async fn health(url: &str, headroom: bool) -> Option<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let endpoint = if headroom { "health" } else { "global/health" };
    let r = client.get(format!("{url}/{endpoint}")).send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    if headroom {
        return Some(json!({}));
    }
    let data = r.json::<Value>().await.ok()?;
    (data["healthy"] == true).then_some(data)
}
async fn local(app: &App, slot: &mut Slot, action: &str, headroom: bool) -> Result<Response> {
    slot.reap()?;
    let url = if headroom {
        app.store
            .run(|db| {
                Ok(dashboard::values(db, "settings")?
                    .get("headroomUrl")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("http://localhost:8787")
                    .to_owned())
            })
            .await?
    } else {
        env::var("OPENCODE_SERVER_URL").unwrap_or_else(|_| "http://127.0.0.1:4096".into())
    };
    let url = url.trim_end_matches('/');
    let Ok(u) = reqwest::Url::parse(url) else {
        return Ok(bad("Invalid service URL"));
    };
    let port = u.port().unwrap_or(if headroom { 8787 } else { 4096 });
    let allowed = matches!(u.host_str(), Some("127.0.0.1" | "localhost"))
        && u.scheme() == "http"
        && u.username().is_empty()
        && u.password().is_none()
        && u.port().is_some();
    if !allowed && action == "start" {
        return Ok(bad("Local service URL required"));
    }
    let binary = find(if headroom { "headroom" } else { "opencode" });
    let pid = slot.child.as_ref().and_then(Child::id);
    if action == "stop" {
        slot.stop().await?;
        if headroom {
            return Ok(if let Some(p) = pid {
                Json(json!({"stopped":true,"pid":p})).into_response()
            } else {
                json_response(
                    StatusCode::CONFLICT,
                    json!({"stopped":false,"reason":"not_running"}),
                )
            });
        }
    }
    let mut state = if allowed {
        health(url, headroom).await
    } else {
        None
    };
    if action == "start" {
        if headroom {
            if let Some(pid) = pid {
                return Ok(
                    Json(json!({"success":true,"pid":pid,"alreadyRunning":true})).into_response(),
                );
            }
            if state.is_some() {
                return Ok(Json(
                    json!({"success":true,"running":true,"external":true,"alreadyRunning":true}),
                )
                .into_response());
            }
        }
        if state.is_none() && !slot.running() {
            let Some(program) = binary.as_ref() else {
                return Ok(service_error(
                    if headroom {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    },
                    "Service binary not installed",
                ));
            };
            let mut cmd = command(program.clone());
            if headroom {
                cmd.args(["proxy", "--port", &port.to_string()]);
            } else {
                cmd.args([
                    "serve",
                    "--port",
                    &port.to_string(),
                    "--hostname",
                    "127.0.0.1",
                ]);
            }
            slot.child = Some(cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn()?);
            if headroom {
                return Ok(Json(json!({"success":true,"pid":slot.child.as_ref().and_then(Child::id),"alreadyRunning":false})).into_response());
            }
            for _ in 0..50 {
                sleep(Duration::from_millis(100)).await;
                slot.reap()?;
                if !slot.running() {
                    break;
                }
                state = health(url, false).await;
                if state.is_some() {
                    break;
                }
            }
            if state.is_none() {
                slot.stop().await?;
                return Ok(service_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "OpenCode did not become healthy",
                ));
            }
        }
    }
    let pid = slot.child.as_ref().and_then(Child::id);
    let running = state.is_some();
    if headroom {
        let python = [
            "python3.14",
            "python3.13",
            "python3.12",
            "python3.11",
            "python3.10",
            "python3",
        ]
        .into_iter()
        .find(|p| find(p).is_some());
        return Ok(Json(json!({"installed":binary.is_some(),"path":binary,"running":running,"python":python,"localUrl":allowed,"canStart":allowed&&(binary.is_some()||running),"url":url,"managedPid":pid})).into_response());
    }
    Ok(Json(json!({"tool":"opencode-server","state":if running{"running"}else{"stopped"},"pid":pid,"port":port,"health":if running{"ok"}else{"unknown"},"startedAt":null,"lastError":null,"installedVersion":state.as_ref().and_then(|v|v.get("version")),"latestVersion":null,"updateAvailable":false,"autoStart":false,"adopted":false,"autoRestartAdopted":false,"url":url,"managed":slot.running()})).into_response())
}
