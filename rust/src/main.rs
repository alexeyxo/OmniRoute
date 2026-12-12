use anyhow::{Context, Result, ensure};
use std::{env, fs, net::SocketAddr, path::Path};

#[tokio::main]
async fn main() -> Result<()> {
    if env::args().nth(1).as_deref() == Some("--version") {
        println!("omniroute {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if matches!(env::args().nth(1).as_deref(), Some("--mcp-stdio" | "--mcp")) {
        let data = std::path::PathBuf::from(
            env::var_os("DATA_DIR").unwrap_or_else(|| ".data/native".into()),
        );
        return omniroute::mcp_stdio(&data).await;
    }
    let native = env::args().nth(1).as_deref() == Some("--server");
    let dashboard = env::var_os("OMNIROUTE_DASHBOARD_DB").is_some();
    let file = if dashboard {
        None
    } else {
        env::args()
            .nth(1)
            .or_else(|| env::var("OMNIROUTE_CONFIG").ok())
            .or_else(|| {
                Path::new("omniroute.local.json")
                    .exists()
                    .then(|| "omniroute.local.json".into())
            })
    };
    if matches!(file.as_deref(), Some("-h" | "--help")) {
        println!(
            "omniroute --server | --mcp-stdio | [config.json]\nDefault: omniroute.local.json or provider environment variables.\nAPI_HOST=127.0.0.1 PORT=20128 OMNIROUTE_API_KEY=<client token>"
        );
        return Ok(());
    }
    let addr: SocketAddr = format!(
        "{}:{}",
        env::var("API_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
        env::var("API_PORT")
            .or_else(|_| env::var("PORT"))
            .unwrap_or_else(|_| "20128".into())
    )
    .parse()
    .context("Invalid API_HOST or port")?;
    ensure!(
        !dashboard || addr.ip().is_loopback(),
        "The dashboard service must bind to loopback"
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    if native {
        ensure!(
            addr.ip().is_loopback(),
            "The native dashboard binds to loopback. Use a reverse proxy for remote access."
        );
        let dir = std::path::PathBuf::from(
            env::var_os("DATA_DIR").unwrap_or_else(|| ".data/native".into()),
        );
        let addr = listener.local_addr()?;
        let mut listener = listener;
        loop {
            let (app, signal) = omniroute::server(&dir, addr.port())?;
            let mut wait = signal.subscribe();
            let stop = signal.clone();
            println!("OmniRoute http://{addr}/dashboard");
            let server = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                tokio::select! {
                   _=tokio::signal::ctrl_c()=>{stop.send_replace(Some(omniroute::Shutdown::Stop));},
                   _=wait.changed()=>{},
                }
            });
            server.await?;
            match signal.send_replace(None) {
                Some(omniroute::Shutdown::Restart) => (),
                Some(omniroute::Shutdown::Update(release)) => {
                    if let Err(e) = release.activate(addr.port()) {
                        eprintln!("Update failed: {e}");
                    }
                }
                _ => return Ok(()),
            }
            listener = tokio::net::TcpListener::bind(addr).await?;
        }
    }
    let key = env::var("OMNIROUTE_API_KEY")
        .or_else(|_| env::var("ROUTER_API_KEY"))
        .ok()
        .filter(|s| !s.trim().is_empty());
    ensure!(
        key.is_some()
            || (addr.ip().is_loopback()
                && !matches!(env::var("REQUIRE_API_KEY").as_deref(), Ok("true" | "1"))),
        "Set OMNIROUTE_API_KEY before exposing the gateway or requiring client keys"
    );
    let config = file.as_ref().map(fs::read_to_string).transpose()?;
    let app = omniroute::gateway(config.as_deref(), key)?;

    if dashboard {
        println!("READY {}", listener.local_addr()?.port());
    }
    eprintln!(
        "OmniRoute listening on http://{}/v1",
        listener.local_addr()?
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
