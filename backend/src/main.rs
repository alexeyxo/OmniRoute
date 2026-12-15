use anyhow::{Context, Result, ensure};
use std::{env, fs, net::SocketAddr, path::Path};

fn main() -> Result<()> {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--server")) {
        use rusqlite::ffi;
        // A savepoint journal can exceed SQLite's 64 KiB default after only
        // sixteen 4 KiB pages. Keep ordinary batches in memory and still
        // spill larger journals to disk. This does not change WAL durability.
        const SPILL_BYTES: std::ffi::c_int = 1024 * 1024;
        // The bundled SQLite serializes allocation statistics across all
        // connections. Native storage uses per-connection cache budgets, not
        // SQLite's global heap limits. Keep the counters when explicitly asked.
        let stats = env::var("OMNIROUTE_SQLITE_MEMSTATUS").as_deref() == Ok("1");
        for (option, value) in [
            (ffi::SQLITE_CONFIG_STMTJRNL_SPILL, SPILL_BYTES),
            (ffi::SQLITE_CONFIG_MEMSTATUS, std::ffi::c_int::from(stats)),
        ] {
            // SAFETY: process-global configuration runs once, before SQLite
            // initialization or any Tokio threads. Both options take one C int.
            let rc = unsafe { ffi::sqlite3_config(option, value) };
            if rc != ffi::SQLITE_OK {
                eprintln!("SQLite configuration {option} unavailable ({rc}), keeping default");
            }
        }
    }
    run()
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn run() -> Result<()> {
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
    if env::args().nth(1).as_deref() == Some("--import-typescript") {
        ensure!(
            env::args_os().len() == 3,
            "Expected one offline SQLite snapshot"
        );
        let data = env::var_os("DATA_DIR").context("Set DATA_DIR for the destination")?;
        return omniroute::import_typescript(
            Path::new(&env::args_os().nth(2).unwrap()),
            Path::new(&data),
        );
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
            "omniroute --server | --import-typescript <snapshot.sqlite|-> | --mcp-stdio | [config.json]\nDefault: omniroute.local.json or provider environment variables.\nAPI_HOST=127.0.0.1 PORT=20128 OMNIROUTE_API_KEY=<client token>"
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
        if !addr.ip().is_loopback() {
            ensure!(
                env::var("OMNIROUTE_CONTAINER").as_deref() == Ok("1"),
                "Non-loopback binding requires explicit container mode"
            );
            for (key, minimum) in [
                ("INITIAL_PASSWORD", 16),
                ("JWT_SECRET", 32),
                ("STORAGE_ENCRYPTION_KEY", 32),
            ] {
                ensure!(
                    env::var(key).is_ok_and(|v| v.trim().len() >= minimum),
                    "Container mode requires {key} of at least {minimum} bytes"
                );
            }
        }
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
                   _=shutdown_signal()=>{stop.send_replace(Some(omniroute::Shutdown::Stop));},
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
