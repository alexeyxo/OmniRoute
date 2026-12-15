// Only the ignored test process can substitute the network transport.
use super::*;
use std::net::SocketAddr;
pub fn endpoint(raw: &str) -> String {
    let Ok(origin) = env::var("FIXTURE_ORIGIN") else {
        return raw.to_owned();
    };
    let addr: SocketAddr = origin.strip_prefix("http://").unwrap().parse().unwrap();
    assert_eq!(addr.ip(), std::net::Ipv4Addr::LOCALHOST);
    if raw == "http://127.0.0.1:8317/v1/models" {
        return format!("{origin}/fixture/127.0.0.1:8317/v1/models");
    }
    match raw.strip_prefix("https://") {
        Some(path) => format!("{origin}/fixture/{path}"),
        None => raw.to_owned(),
    }
}
#[tokio::test]
#[ignore = "Started in isolation by compare-backends.mjs --positive"]
async fn fixture_server() -> Result<()> {
    let port = env::var("API_PORT")?.parse::<u16>()?;
    let home = std::path::PathBuf::from(env::var("HOME")?);
    ensure!(
        home.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("omni-perf-"),
        "Expected disposable home"
    );
    let dir = home.join("data");
    ensure!(
        std::path::Path::new(&env::var("DATA_DIR")?) == dir && !dir.exists(),
        "Expected empty data directory"
    );
    let _ = env::var("FIXTURE_ORIGIN")?;
    let (router, _signal) = server(&dir, port)?;
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!("Fixture http://{}", socket.local_addr()?);
    axum::serve(
        socket,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
