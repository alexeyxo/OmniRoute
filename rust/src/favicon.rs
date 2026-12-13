use super::*;
use axum::http::header;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::net::{IpAddr, SocketAddr};
const LIMIT: usize = 50 * 1024;

fn allowed(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/x-icon" | "image/svg+xml" | "image/gif" | "image/webp" | "image/jpeg"
    )
}
fn inline(uri: &str) -> Option<(String, Vec<u8>)> {
    let (mime, data) = uri.strip_prefix("data:")?.split_once(";base64,")?;
    if !allowed(mime) || data.len() > LIMIT.div_ceil(3) * 4 {
        return None;
    }
    let bytes = STANDARD.decode(data).ok()?;
    (!bytes.is_empty() && bytes.len() <= LIMIT).then(|| (mime.to_owned(), bytes))
}

pub(crate) fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..128).contains(&b))
                && !(a == 192 && ((b == 0 && c == 0) || (b == 88 && c == 99)))
                && !(a == 198 && (b == 18 || b == 19))
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            (0x2000..0x4000).contains(&a)
                && a != 0x2002
                && a != 0x3fff
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
        }
    }
}

async fn download(url: reqwest::Url, host: &str, address: SocketAddr) -> Result<(String, Vec<u8>)> {
    // Pin the verified DNS answer and never forward cookies or credentials.
    let mut res = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve(host, address)
        .build()?
        .get(url)
        .header(header::USER_AGENT, "OmniRoute/1.0")
        .send()
        .await?;
    ensure!(
        res.status().is_success() && res.content_length().unwrap_or_default() <= LIMIT as u64,
        "Invalid icon response"
    );
    let mime = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    ensure!(allowed(&mime), "Unsupported icon");
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= LIMIT, "Icon too large");
        bytes.extend_from_slice(&chunk);
    }
    ensure!(!bytes.is_empty(), "Empty icon");
    Ok((mime, bytes))
}
async fn remote(input: &str) -> Result<(String, Vec<u8>)> {
    ensure!(input.len() <= 4096, "Invalid icon URL");
    let url = reqwest::Url::parse(input)?;
    ensure!(
        matches!(url.scheme(), "https" | "http")
            && url.username().is_empty()
            && url.password().is_none()
            && matches!(url.port_or_known_default(), Some(80 | 443)),
        "Invalid icon URL"
    );
    let host = url.host_str().unwrap_or_default().to_owned();
    let name = host.trim_end_matches('.');
    ensure!(
        !name.is_empty()
            && name != "localhost"
            && !name.ends_with(".localhost")
            && !name.ends_with(".local"),
        "Invalid icon host"
    );
    let port = url.port_or_known_default().unwrap();
    let address = if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        SocketAddr::new(ip, port)
    } else {
        ensure!(name.contains('.'), "Expected public host");
        let mut addresses = tokio::net::lookup_host((host.as_str(), port)).await?;
        let first = addresses
            .next()
            .ok_or_else(|| anyhow::anyhow!("Unresolved host"))?;
        ensure!(addresses.all(|a| public(a.ip())), "Nonpublic address");
        first
    };
    ensure!(public(address.ip()), "Nonpublic address");
    download(url, &host, address).await
}
pub async fn get_icon(State(app): State<App>) -> Response {
    let (inline_data, url) = match app
        .store
        .run(|db| {
            let mut settings = dashboard::values(db, "settings")?;
            Ok((
                settings.remove("customFaviconBase64"),
                settings.remove("customFaviconUrl"),
            ))
        })
        .await
    {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let data = if let Some(v) = inline_data
        .as_ref()
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        inline(v)
    } else if let Some(url) = url.as_ref().and_then(Value::as_str) {
        tokio::time::timeout(Duration::from_secs(5), remote(url))
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        None
    };
    if let Some((mime, bytes)) = data {
        return (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "private, max-age=300".to_owned()),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "sandbox; default-src 'none'".to_owned(),
                ),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            ],
            bytes,
        )
            .into_response();
    }
    axum::response::Redirect::temporary("/favicon.svg").into_response()
}

#[tokio::test]
async fn bounded_images() -> Result<()> {
    for ip in [
        "0.0.0.0",
        "127.0.0.1",
        "10.0.0.1",
        "192.168.0.1",
        "169.254.1.1",
        "100.64.0.1",
        "::1",
        "::ffff:127.0.0.1",
        "fe80::1",
        "fc00::1",
    ] {
        assert!(!public(ip.parse()?))
    }
    assert!(public("1.1.1.1".parse()?));
    for url in [
        "http://127.0.0.1",
        "http://[::1]",
        "file:///icon.png",
        "https://localhost",
        "http://user:pass@host/",
    ] {
        assert!(remote(url).await.is_err())
    }
    let router = Router::new()
        .route(
            "/valid",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], vec![1u8, 2, 3]) }),
        )
        .route(
            "/redirect",
            get(|| async { axum::response::Redirect::temporary("/valid") }),
        )
        .route(
            "/large",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], vec![0u8; LIMIT + 1]) }),
        )
        .route("/html", get(|| async { "not an icon" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let url = |path: &str| reqwest::Url::parse(&format!("http://icon.test:{}/{path}", addr.port()));
    assert_eq!(
        download(url("valid")?, "icon.test", addr).await?.1,
        vec![1, 2, 3]
    );
    for path in ["redirect", "large", "html"] {
        assert!(download(url(path)?, "icon.test", addr).await.is_err())
    }
    task.abort();
    Ok(())
}
