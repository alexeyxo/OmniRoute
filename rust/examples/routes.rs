// Test-only router instrumentation. Expose Axum's matched template so static files,
// the dashboard fallback and unrelated dynamic routes cannot count as API handlers.
use axum::{
    extract::{MatchedPath, Request},
    middleware::{self, Next},
    response::Response,
};
use std::{env, net::SocketAddr, path::PathBuf};

async fn mark_route(req: Request, next: Next) -> Response {
    let path = req.extensions().get::<MatchedPath>().cloned();
    let mut response = next.run(req).await;
    if let Some(path) = path {
        response
            .headers_mut()
            .insert("x-test-route", path.as_str().parse().unwrap());
    }
    response
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = PathBuf::from(env::var_os("DATA_DIR").expect("use rust/tests/methods.mjs"));
    let port = env::var("ROUTE_FIXTURE_PORT")
        .unwrap_or_else(|_| "0".into())
        .parse::<u16>()?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    let (router, _signal) = omniroute::server(&dir, addr.port())?;
    let router = if let Ok(port) = env::var("MEDIA_FIXTURE_PORT") {
        router.layer(axum::Extension(omniroute::AudioFixturePort(port.parse()?)))
    } else {
        router
    };
    let app = router.layer(middleware::from_fn(mark_route));
    println!("OmniRoute http://{addr}/dashboard");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
