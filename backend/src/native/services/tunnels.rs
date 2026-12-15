//! Local-only tunnel administration. Never invoke a shell or accept command lines.
use super::*;
use local::{command, find, output};
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::time::timeout;

#[derive(Default)]
pub(super) struct StateData {
    ngrok: Option<(Child, String)>,
    login: Option<Child>,
}
pub(super) fn routes() -> Router<App> {
    let mut r = Router::new()
        .route("/api/tunnels/ngrok", get(handle).post(handle))
        .route("/api/tunnels/tailscale", get(handle))
        .route("/api/tunnels/tailscale/check", get(handle))
        .route("/api/tunnels/tailscale/install", post(install));
    for action in ["enable", "disable", "start-daemon", "login"] {
        r = r.route(&format!("/api/tunnels/tailscale/{action}"), post(handle))
    }
    r
}
fn failed(s: &str) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":s}))).into_response()
}
fn token() -> Option<String> {
    env::var("NGROK_AUTHTOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
}
async fn ngrok(state: &mut StateData, port: u16, v: &Value, read: bool) -> Result<Response> {
    let target = format!("http://127.0.0.1:{port}");
    let binary = find("ngrok");
    if let Some((child, _)) = &mut state.ngrok
        && child.try_wait()?.is_some()
    {
        state.ngrok = None
    }
    let action = v["action"].as_str().unwrap_or_default();
    if !read {
        match action {
            "disable" => {
                if let Some((mut child, _)) = state.ngrok.take() {
                    child.kill().await?
                }
            }
            "enable" if state.ngrok.is_none() => {
                let Some(bin) = binary.clone() else {
                    return Ok(failed("ngrok is not installed"));
                };
                let Some(key) = v["authToken"]
                    .as_str()
                    .filter(|k| !k.trim().is_empty() && k.len() <= 4096)
                    .map(str::to_owned)
                    .or_else(token)
                else {
                    return Ok(Json(json!({"success":true,"action":action,"status":{
                        "installed":true,"supported":true,"running":false,"targetUrl":target,
                        "publicUrl":null,"apiUrl":null,"lastError":"An ngrok authtoken is required.","phase":"needs_auth"
                    }})).into_response());
                };
                let mut child = command(bin)
                    .args(["http", &target, "--log=stdout", "--log-format=json"])
                    .env("NGROK_AUTHTOKEN", key)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()?;
                let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
                let address = timeout(Duration::from_secs(12), async {
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Ok(event) = serde_json::from_str::<Value>(&line)
                            && let Some(s) = event["url"].as_str()
                            && let Ok(u) = reqwest::Url::parse(s)
                            && u.scheme() == "https"
                            && u.host_str().is_some()
                        {
                            return Some(u.origin().ascii_serialization());
                        }
                    }
                    None
                })
                .await
                .ok()
                .flatten();
                let Some(public) = address else {
                    return Ok(failed("Failed to start the ngrok tunnel."));
                };
                tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
                state.ngrok = Some((child, public))
            }
            "enable" => {}
            _ => return Ok(bad("Invalid action")),
        }
    }
    let public = state.ngrok.as_ref().map(|(_, s)| s.as_str());
    let phase = if public.is_some() {
        "running"
    } else if binary.is_none() {
        "not_installed"
    } else if token().is_some() {
        "stopped"
    } else {
        "needs_auth"
    };
    let status = json!({"installed":binary.is_some(),"supported":true,"running":public.is_some(),"targetUrl":target,"publicUrl":public,"apiUrl":public.map(|s|format!("{s}/v1")),"lastError":null,"phase":phase});
    Ok(Json(if read {
        status
    } else {
        json!({"success":true,"action":action,"status":status})
    })
    .into_response())
}
async fn tailscale(args: &[&str]) -> Option<Value> {
    let out = output("tailscale", args, 6).await?;
    serde_json::from_slice(&out.stdout).ok()
}
async fn status(app: &App, check: bool) -> Result<Value> {
    let installed = find("tailscale");
    let (info, funnel) = tokio::join!(
        tailscale(&["status", "--json"]),
        tailscale(&["funnel", "status", "--json"])
    );
    let data = info.unwrap_or_default();
    let online = data["BackendState"] == "Running";
    let funnel = match funnel {
        Some(v) => v,
        None => tailscale(&["serve", "status", "--json"])
            .await
            .unwrap_or_default(),
    };
    let running = funnel["AllowFunnel"]
        .as_object()
        .is_some_and(|o| o.values().any(|b| b == true));
    let url = data["Self"]["DNSName"]
        .as_str()
        .map(|s| s.trim_end_matches('.'))
        .filter(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        })
        .map(|s| format!("https://{s}"));
    let phase = if installed.is_none() {
        "not_installed"
    } else if running {
        "running"
    } else if data.is_object() && !online {
        "needs_login"
    } else {
        "stopped"
    };
    let mut status = json!({"installed":installed.is_some(),"supported":cfg!(any(target_os="macos",target_os="linux",windows)),"managedInstall":false,"installSource":installed.as_ref().map(|_|"path"),"binaryPath":installed,"loggedIn":online,"daemonRunning":data.is_object(),"running":running,"tunnelUrl":url,"apiUrl":url.map(|s|format!("{s}/v1")),"platform":match env::consts::OS{"macos"=>"darwin","windows"=>"win32",p=>p},"brewAvailable":find("brew").is_some(),"lastError":null,"pid":null});
    if !check {
        let enabled = app
            .store
            .run(|db| panel_value(db, "tailscaleEnabled"))
            .await?;
        status["enabled"] = json!(running && enabled == true);
        status["phase"] = json!(phase)
    }
    Ok(status)
}
fn panel_value(db: &Connection, k: &str) -> Result<Value> {
    crate::native::panel::getv(db, "settings", k)
}
async fn persist(app: &App, enabled: bool, link: Value) -> Result<()> {
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            crate::native::panel::put(&tx, "settings", "tailscaleEnabled", &json!(enabled))?;
            crate::native::panel::put(&tx, "settings", "tailscaleUrl", &link)?;
            tx.commit()?;
            Ok(())
        })
        .await
}
async fn login(state: &mut StateData) -> Result<Option<String>> {
    let Some(bin) = find("tailscale") else {
        return Ok(None);
    };
    if let Some(mut old) = state.login.take() {
        let _ = old.kill().await;
    }
    let mut child = command(bin)
        .args(["login", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let found = timeout(Duration::from_secs(10), async {
        while let Ok(Some(line)) = lines.next_line().await {
            let value: Value = serde_json::from_str(&line).unwrap_or_default();
            let s = value["AuthURL"]
                .as_str()
                .or(value["authUrl"].as_str())
                .unwrap_or(line.trim());
            if s.starts_with("https://login.tailscale.com/") {
                return Some(s.to_string());
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    if found.is_some() {
        state.login = Some(child);
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    }
    Ok(found)
}
async fn run(app: &App, path: &str, v: Value, read: bool) -> Result<Response> {
    let server = app.server.as_ref().unwrap();
    let port = server.port;
    let mut state = server.services.tunnels.lock().await;
    if path.ends_with("ngrok") {
        return ngrok(&mut state, port, &v, read).await;
    }
    let action = path.rsplit('/').next().unwrap_or_default();
    let before = status(app, action == "check").await?;
    if read {
        return Ok(Json(before).into_response());
    }
    if action == "start-daemon" {
        if before["daemonRunning"] != true {
            let (bin, args): (&str, &[&str]) = match env::consts::OS {
                "macos" => ("brew", &["services", "start", "tailscale"]),
                "windows" => ("sc.exe", &["start", "Tailscale"]),
                _ => ("systemctl", &["start", "tailscaled"]),
            };
            if !output(bin, args, 20)
                .await
                .is_some_and(|o| o.status.success())
            {
                return Ok(failed("Failed to start the Tailscale daemon."));
            }
        }
        return Ok(Json(json!({"success":true,"status":status(app,false).await?})).into_response());
    }
    if matches!(action, "login" | "enable") && before["loggedIn"] != true {
        let Some(auth_url) = login(&mut state).await? else {
            return Ok(failed("Failed to start the Tailscale login."));
        };
        return Ok(Json(if action == "login" {
            json!({"authUrl":auth_url})
        } else {
            json!({"success":false,"needsLogin":true,"authUrl":auth_url,"status":before})
        })
        .into_response());
    }
    if action == "login" {
        return Ok(Json(json!({"alreadyLoggedIn":true})).into_response());
    }
    let enabled = action == "enable";
    let owned = app
        .store
        .run(|db| panel_value(db, "tailscaleEnabled"))
        .await?
        == true;
    if before["running"] == true && !owned {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({"error":"Another Tailscale Funnel is already running"})),
        )
            .into_response());
    }
    if enabled != (before["running"] == true) {
        let port = port.to_string();
        let args = if enabled {
            vec!["funnel", "--bg", &port]
        } else {
            vec!["funnel", &port, "off"]
        };
        let ok = output("tailscale", &args, 20)
            .await
            .is_some_and(|o| o.status.success());
        if !ok {
            return Ok(failed("Failed to update the Tailscale Funnel."));
        }
    }
    let mut after = status(app, false).await?;
    if (after["running"] == true) != enabled {
        return Ok(failed("Tailscale state did not change."));
    }
    persist(
        app,
        enabled,
        if enabled {
            after["tunnelUrl"].clone()
        } else {
            json!("")
        },
    )
    .await?;
    after["enabled"] = enabled.into();
    let mut result = json!({"success":true,"status":after});
    if enabled {
        for k in ["tunnelUrl", "apiUrl"] {
            result[k] = after[k].clone()
        }
    }
    Ok(Json(result).into_response())
}
async fn handle(
    State(app): State<App>,
    h: HeaderMap,
    uri: Uri,
    m: Method,
    b: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let v = if b.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&b) {
            Ok(v) if v.is_object() => v,
            _ => return bad("Invalid JSON body"),
        }
    };
    run(&app, uri.path(), v, m == Method::GET)
        .await
        .unwrap_or_else(|_| failed("Tunnel operation failed"))
}
async fn install(State(app): State<App>, h: HeaderMap, b: axum::body::Bytes) -> Response {
    use axum::response::sse::{Event, Sse};
    if !auth::valid(&app, &h) {
        return denied();
    }
    if !b.is_empty() && !serde_json::from_slice::<Value>(&b).is_ok_and(|v| v.is_object()) {
        return bad("Invalid JSON body");
    }
    let stream = async_stream::stream! {
    let _lock=app.server.as_ref().unwrap().services.tunnels.lock().await;
    let progress=|message:&str| Event::default().event("progress").data(json!({"message":message}).to_string());
    yield Ok::<_,std::convert::Infallible>(progress("Checking existing Tailscale installation..."));
    if find("tailscale").is_some(){
        yield Ok(progress("Tailscale is already installed."));
    }else{
    let (bin,args):(&str,&[&str])=match env::consts::OS{"macos"=>("brew",&["install","tailscale"]),"windows"=>("winget",&["install","--id","Tailscale.Tailscale","--exact"]),_=>("apt-get",&["install","-y","tailscale"])};
    let _=output(bin,args,180).await;
    }
    yield Ok(progress("Ensuring the Tailscale daemon is available..."));
    if let Ok(v)=status(&app,false).await && v["installed"]==true{
    yield Ok(Event::default().event("done").data(json!({"success":true,"status":v}).to_string()));
    }else{yield Ok(Event::default().event("error").data(json!({"error":"Failed to install Tailscale."}).to_string()));}
    };
    let mut res = Sse::new(stream).into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    res
}
