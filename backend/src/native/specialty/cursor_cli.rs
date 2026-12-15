//! Direct Cursor CLI endpoint for clients explicitly configured to use OmniRoute.
//! Local JWTs are never sent upstream. Only the configured Cursor account authenticates RPCs.
use super::*;
use axum::body::Body;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
const EXCHANGE: &str = "/auth/exchange_user_api_key";
const UPSTREAM: &str = "https://api2.cursor.sh";
pub(super) fn routes() -> Router<App> {
    Router::new().route("/api/cursor-cli/{*path}", get(handle).post(handle))
}
fn problem(status: u16, code: &str, message: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        [("cache-control", "no-store")],
        Json(json!({"code":code,"message":message})),
    )
        .into_response()
}
fn expired() -> Response {
    problem(
        401,
        "unauthenticated",
        "Missing or expired OmniRoute Cursor CLI session token",
    )
}
async fn handle(State(app): State<App>, fixture: Fixture, req: Request) -> Response {
    run(app, fixture, req)
        .await
        .unwrap_or_else(|_| problem(502, "unavailable", "Cursor upstream request failed"))
}
async fn run(app: App, fixture: Fixture, req: Request) -> Result<Response> {
    let (head, body) = req.into_parts();
    let path = head.uri.path().trim_start_matches("/api/cursor-cli");
    let ip = head
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|p| p.0.ip().to_canonical());
    let token = head
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned();
    let secret = app.server.as_ref().unwrap().jwt.as_bytes();
    let endpoint = head.uri.path().to_owned();
    if path == EXCHANGE {
        if head.method != Method::POST {
            return Ok(problem(405, "unimplemented", "Use POST"));
        }
        let Ok(b) = to_bytes(body, 16384).await else {
            return Ok(problem(413, "invalid_argument", "Body too large"));
        };
        if !b.trim_ascii().is_empty() {
            let Ok(v) = serde_json::from_slice::<Value>(&b) else {
                return Ok(problem(400, "invalid_argument", "Body must be JSON"));
            };
            if !v.is_object() {
                return Ok(problem(
                    400,
                    "invalid_argument",
                    "Body must be a JSON object",
                ));
            }
        }
        let policy = app
            .store
            .run(move |db| keys::authorize_client(db, token, None, false, false, (ip, &endpoint)))
            .await?;
        let Ok(p) = policy else {
            return Ok(problem(
                401,
                "unauthenticated",
                "CURSOR_API_KEY must be an OmniRoute API key when OmniRoute requires API keys",
            ));
        };
        let now = routing::timestamp();
        let claims = json!({"sub":p.id,"name":p.name,"iss":"omniroute","aud":"cursor-cli","iat":now,"exp":now+3600});
        let jwt = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(secret),
        )?;
        return Ok((
            [("cache-control", "no-store")],
            Json(json!({"accessToken":jwt,"refreshToken":jwt})),
        )
            .into_response());
    }
    let mut checks = Validation::new(Algorithm::HS256);
    checks.leeway = 0;
    checks.set_issuer(&["omniroute"]);
    checks.set_audience(&["cursor-cli"]);
    checks.set_required_spec_claims(&["sub", "exp", "iss", "aud"]);
    let Ok(jwt) = decode::<Value>(&token, &DecodingKey::from_secret(secret), &checks) else {
        return Ok(expired());
    };
    let Some(id) = jwt.claims["sub"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != "anonymous")
        .map(str::to_owned)
    else {
        return Ok(expired());
    };
    if !(path.starts_with("/aiserver.v1.")
        || path.starts_with("/agent.v1.")
        || path == "/v1/traces")
        || path.contains("..")
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
    {
        return Ok(problem(400, "invalid_argument", "Unsupported Cursor RPC"));
    }
    let selected = app.store.run(move |db| {
            let Some(p) = keys::cursor_policy(db, id, (ip, &endpoint))? else {
                return Ok(None);
            };
            let allowed = json!(p.connections).to_string();
            let credential=db.query_row("SELECT coalesce(nullif(access_token,''),api_key) FROM provider_connections WHERE provider='cursor-api' AND is_active=1 AND coalesce(nullif(access_token,''),nullif(api_key,'')) IS NOT NULL AND (json_array_length(?1)=0 OR id IN (SELECT value FROM json_each(?1))) AND coalesce(unixepoch(rate_limited_until),0)<=unixepoch() ORDER BY priority,updated_at DESC LIMIT 1",[allowed],|r|r.get::<_,String>(0)).optional()?;
            Ok(Some(credential))
    }).await?;
    let Some(key) = selected else {
        return Ok(expired());
    };
    let Some(raw) = key else {
        return Ok(problem(503, "unavailable", "No usable Cursor connection"));
    };
    let key = app.shared.as_ref().unwrap().decode(raw)?;
    let c = client()?;
    let bearer = if key.starts_with("crsr_") {
        let (s, v) = fetch(
            c.post(url(&format!("{UPSTREAM}{EXCHANGE}"), &fixture))
                .bearer_auth(&key)
                .json(&json!({})),
        )
        .await?;
        if !s.is_success() || !nonempty(&v["accessToken"]) {
            return Ok(problem(502, "unavailable", "Cursor key exchange failed"));
        }
        string(&v["accessToken"]).to_owned()
    } else {
        key
    };
    let mut request = c
        .request(head.method, url(&format!("{UPSTREAM}{path}"), &fixture))
        .bearer_auth(bearer);
    for k in [
        "content-type",
        "accept",
        "connect-protocol-version",
        "connect-timeout-ms",
        "connect-content-encoding",
        "connect-accept-encoding",
        "x-cursor-client-version",
        "x-cursor-client-type",
        "user-agent",
    ] {
        if let Some(v) = head.headers.get(k) {
            request = request.header(k, v)
        }
    }
    let Ok(b) = to_bytes(body, 16 * 1024 * 1024).await else {
        return Ok(problem(413, "invalid_argument", "Body too large"));
    };
    let r = request.body(b).send().await?;
    let mut response = Response::builder()
        .status(r.status())
        .header("cache-control", "no-store");
    for k in [
        "content-type",
        "connect-content-encoding",
        "connect-protocol-version",
        "x-request-id",
        "grpc-status",
        "grpc-message",
    ] {
        if let Some(v) = r.headers().get(k) {
            response = response.header(k, v)
        }
    }
    Ok(response.body(Body::from_stream(r.bytes_stream()))?)
}
