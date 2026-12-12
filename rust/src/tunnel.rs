// Only a separate, key-protected inference listener can be published.
// Never pass the dashboard's port or process environment to cloudflared.
use super::*;
use axum::http::{HeaderMap, Method, header};
use std::{net::SocketAddr, path::PathBuf, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    task::JoinHandle,
};

pub struct Tunnel {
    child: Child,
    listener: JoinHandle<()>,
    reader: JoinHandle<()>,
    target: String,
    url: String,
}
impl Drop for Tunnel {
    fn drop(&mut self) {
        self.listener.abort();
        self.reader.abort();
        let _ = self.child.start_kill();
    }
}
fn binary() -> Option<PathBuf> {
    let file = PathBuf::from(env::var_os("OMNIROUTE_CLOUDFLARED")?);
    (file.is_absolute() && file.is_file()).then_some(file)
}
async fn require_key(State(app): State<App>, mut req: Request, next: Next) -> Response {
    let h = req.headers_mut();
    h.remove(header::COOKIE);
    if !h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.starts_with("Bearer ") && s.len() > 7)
        && !h.contains_key("x-api-key")
        && !h.contains_key("x-goog-api-key")
    {
        return error(StatusCode::UNAUTHORIZED, "API key required");
    }
    h.insert(header::HOST, HeaderValue::from_static("127.0.0.1"));
    if let Some(ip) = h
        .get("cf-connecting-ip")
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.parse().ok())
    {
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::new(ip, 0)));
    }
    native::guard(app, req, next).await
}
async fn launch(app: App, bin: PathBuf) -> Result<Tunnel> {
    let server = app.server.as_ref().unwrap();
    let home = server.data.join("tunnel");
    tokio::fs::create_dir_all(&home).await?;
    let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let target = format!("http://{}", sock.local_addr()?);
    let mut router = Router::new().route("/v1/models", get(models));
    for endpoint in proxy::PATHS.iter().filter(|s| **s != "search") {
        router = router.route(&format!("/v1/{endpoint}"), post(proxy::forward));
    }
    let router = router
        .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), require_key))
        .with_state(app.clone());
    let mut child = Command::new(bin)
        .args(["tunnel", "--no-autoupdate", "--url", &target])
        .env_clear()
        .env("HOME", &home)
        .current_dir(&home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let url = tokio::time::timeout(Duration::from_secs(30), async {
        let pattern = regex::Regex::new(r"https://[a-z0-9-]+\.trycloudflare\.com\b")?;
        while let Some(line) = lines.next_line().await? {
            if let Some(m) = pattern.find(&line)
                && m.as_str() != "https://api.trycloudflare.com"
            {
                return Ok(m.as_str().to_owned());
            }
        }
        anyhow::bail!("No public URL reported")
    })
    .await??;
    let reader = tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    let mut shutdown = server.shutdown.subscribe();
    let listener = tokio::spawn(async move {
        let serve = axum::serve(
            sock,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        );
        tokio::select! {_=serve.into_future()=>(),_=shutdown.changed()=>()}
    });
    Ok(Tunnel {
        child,
        listener,
        reader,
        target,
        url,
    })
}
pub async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Sign in to manage tunnels");
    }
    let data: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let mut active = app.server.as_ref().unwrap().tunnel.lock().await;
    if let Some(t) = active.as_mut()
        && (t.listener.is_finished() || !matches!(t.child.try_wait(), Ok(None)))
    {
        active.take();
    }
    let bin = binary();
    if method == Method::POST {
        match data["action"].as_str() {
            Some("disable") => {
                if let Some(mut t) = active.take() {
                    let _ = t.child.kill().await;
                }
            }
            Some("enable") => {
                let Some(path) = bin.clone() else {
                    return bad("Set OMNIROUTE_CLOUDFLARED to the absolute executable path");
                };
                if active.is_none() {
                    match launch(app.clone(), path).await {
                        Ok(t) => *active = Some(t),
                        Err(e) => return error(StatusCode::BAD_GATEWAY, e),
                    }
                }
            }
            _ => return bad("Expected enable or disable"),
        }
    }
    let t = active.as_ref();
    let server = app.server.as_ref().unwrap();
    let supported = bin.is_some()
        || cfg!(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows"
        ));
    let target = t
        .map(|t| t.target.clone())
        .unwrap_or_else(|| format!("http://127.0.0.1:{}", server.port));
    let phase = if t.is_some() {
        "running"
    } else if bin.is_some() {
        "stopped"
    } else {
        "not_installed"
    };
    let status = json!({"supported":supported,"installSource":bin.as_ref().map(|_|"env"),"logPath":server.data.join("cloudflared/quick-tunnel.log"),"installed":bin.is_some(),"managedInstall":false,"binaryPath":bin,"running":t.is_some(),"pid":t.and_then(|t|t.child.id()),"publicUrl":t.map(|t|&t.url),"apiUrl":t.map(|t|format!("{}/v1",t.url)),"targetUrl":target,"phase":phase,"lastError":null});
    if method == Method::GET {
        Json(status)
    } else {
        Json(json!({"success":true,"action":data["action"],"status":status}))
    }
    .into_response()
}
