// The dashboard and Rust share the existing HS256 session cookie format.
use super::*;
use axum::http::{HeaderMap, header::SET_COOKIE};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
pub(crate) mod access;
mod attempts;
pub(crate) mod ceremony;
mod factor;
mod mfa;
pub(crate) mod oidc;
pub(crate) mod passkeys;
mod sessions;
pub(crate) use attempts::Attempts;
use axum::{Extension, extract::ConnectInfo, http::header};
use rusqlite::{Connection, OptionalExtension, params};
pub(crate) use sessions::screen;
use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
};
type Settings = BTreeMap<String, Value>;
pub(crate) type Peer = Option<Extension<ConnectInfo<SocketAddr>>>;

fn secret(app: &App) -> Option<String> {
    if let Some(s) = &app.server {
        return Some(s.jwt.clone());
    }
    env::var("JWT_SECRET").ok().filter(|s| !s.is_empty())
}
fn session_header(token: &str, https: bool) -> HeaderValue {
    let secure = if https || env::var("AUTH_COOKIE_SECURE").as_deref() == Ok("true") {
        "; Secure"
    } else {
        ""
    };
    let clear = if token.is_empty() {
        "; Max-Age=0"
    } else {
        "; Max-Age=2592000"
    };
    let value = format!("auth_token={token}; Path=/; HttpOnly; SameSite=Lax{secure}{clear}");
    value.parse().unwrap()
}
fn cookie(token: &str, https: bool) -> Response {
    (
        [(SET_COOKIE, session_header(token, https))],
        Json(json!({"success":true})),
    )
        .into_response()
}
pub async fn status(State(app): State<App>, headers: HeaderMap) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    if app.server.is_some() {
        return Json(json!({"authenticated":valid(&app,&headers)})).into_response();
    }
    let token = headers
        .get("x-dashboard-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    let authenticated = secret(&app).is_some_and(|key| {
        decode::<Value>(
            token,
            &DecodingKey::from_secret(key.as_bytes()),
            &validation,
        )
        .is_ok_and(|v| v.claims["authenticated"] == true)
    });
    Json(json!({"authenticated":authenticated})).into_response()
}
pub async fn logout(State(app): State<App>, headers: HeaderMap, peer: Peer) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    if app.server.is_some()
        && let Some(claims) = sessions::claims(&app, &headers, false)
    {
        let ip = address(&peer);
        let saved = app
            .store
            .run(move |db| {
                let tx = db.unchecked_transaction()?;
                sessions::revoke(&tx, &claims)?;
                audit(&tx, "auth.logout.success", true, ip, json!({}))?;
                tx.commit()?;
                Ok(())
            })
            .await;
        if saved.is_err() {
            let mut response = problem(503, "Sign-out could not be completed. Please try again.");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return response;
        }
    }
    cookie("", sessions::secure(&headers))
}
fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("cookie")?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|c| c.trim().strip_prefix("auth_token="))
}

pub fn valid(app: &App, headers: &HeaderMap) -> bool {
    sessions::claims(app, headers, false).is_some()
}
pub fn issue(app: &App) -> Response {
    match sessions::token(app, None) {
        Ok(token) => cookie(&token, false),
        Err(e) => internal(e),
    }
}
pub async fn csrf(State(app): State<App>, headers: HeaderMap) -> Response {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use hmac::{Hmac, Mac};
    use sha2::{Digest, Sha256};
    let mut result = json!({"token":null,"expiresAt":null});
    if let Some(session) = session_cookie(&headers).filter(|_| valid(&app, &headers)) {
        let expiry = chrono::Utc::now().timestamp() + 600;
        let hash = URL_SAFE_NO_PAD.encode(Sha256::digest(session));
        let key = &app.server.as_ref().unwrap().jwt;
        let mut mac =
            Hmac::<Sha256>::new_from_slice(key.trim().as_bytes()).expect("valid HMAC key");
        mac.update(format!("omniroute-dashboard-csrf-v1\n{expiry}\n{hash}").as_bytes());
        let tag = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        result = json!({"token":format!("v1.{expiry}.{tag}"),
            "expiresAt":chrono::DateTime::from_timestamp(expiry,0).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis,true)});
    }
    ([("cache-control", "no-store")], Json(result)).into_response()
}

pub(crate) fn security_routes() -> Router<App> {
    Router::new()
        .route("/api/cli/connect", post(access::connect))
        .route("/api/cli/whoami", get(access::whoami))
        .route("/api/cli/tokens", get(access::list).post(access::mint))
        .route(
            "/api/cli/tokens/{id}",
            axum::routing::delete(access::revoke),
        )
        .route(
            "/api/relay/tokens",
            get(access::relay::list).post(access::relay::mint),
        )
        .route(
            "/api/relay/tokens/{id}",
            get(access::relay::item)
                .patch(access::relay::item)
                .delete(access::relay::item),
        )
        .route("/api/auth/sso/config", get(oidc::sso))
        .route("/api/auth/oidc/login", get(oidc::login))
        .route("/api/auth/oidc/callback", get(oidc::callback))
        .route("/api/auth/mfa/status", get(mfa::status))
        .route("/api/auth/mfa/setup", post(mfa::post))
        .route("/api/auth/mfa/enable", post(mfa::post))
        .route("/api/auth/mfa/disable", post(mfa::post))
        .route("/api/auth/mfa/verify", post(mfa::post))
        .route("/api/auth/passkey/login/options", post(ceremony::handle))
        .route("/api/auth/passkey/login/verify", post(ceremony::handle))
        .route("/api/auth/passkey/register/options", post(ceremony::handle))
        .route("/api/auth/passkey/register/verify", post(ceremony::handle))
        .route("/api/auth/passkey/credentials", get(passkeys::list))
        .route(
            "/api/auth/passkey/credentials/{id}",
            axum::routing::patch(passkeys::change).delete(passkeys::change),
        )
}

fn reply(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}
fn problem(status: u16, message: &str) -> Response {
    problem_with_delay(status, message, None)
}
fn problem_with_delay(status: u16, message: &str, delay: Option<u64>) -> Response {
    let (kind, code) = match status {
        400 => ("invalid_request_error", "bad_request"),
        401 => ("authentication_error", "invalid_api_key"),
        403 => ("permission_error", "permission_denied"),
        404 => ("invalid_request_error", "model_not_found"),
        409 => ("invalid_request_error", ""),
        429 => ("rate_limit_error", "rate_limit_exceeded"),
        _ => ("server_error", "internal_server_error"),
    };
    let mut body = json!({"error":{"message":message,"type":kind,"code":code}});
    if let Some(seconds) = delay {
        let reset = chrono::Utc::now() + chrono::TimeDelta::seconds(seconds as i64);
        body["error"]["retry_after"] = json!(seconds);
        body["error"]["reset_at"] =
            json!(reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    if message == mfa::EXPIRED {
        body["mfaExpired"] = json!(true);
    }
    let mut response = reply(body);
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    response
}
fn failed(_: anyhow::Error) -> Response {
    problem(500, "Internal server error")
}

fn audit(
    db: &Connection,
    action: &str,
    ok: bool,
    peer: Option<IpAddr>,
    metadata: Value,
) -> Result<()> {
    db.execute(
        "INSERT INTO audit_log(action,actor,target,resource_type,status,ip_address,metadata,request_id)
        VALUES(?,?,?,'auth_session',?,?,?,?)",
        params![
            action,
            if ok { "admin" } else { "anonymous" },
            if action.starts_with("cli.connect.") { "cli-access-token" } else { "dashboard-auth" },
            if action == "auth.passkey.login.mfa_required" { "pending" } else if ok { "success" } else { "failed" },
            peer.map(|ip| ip.to_string()),
            metadata.to_string(),
            uuid::Uuid::new_v4().to_string()
        ],
    )?;
    Ok(())
}

enum Lockout {
    Password,
    Mfa,
    Passkey,
}
fn locked(seconds: u64, kind: Lockout) -> Response {
    let message = "Too many failed attempts. Try again later.";
    let mut r = match kind {
        Lockout::Password => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":message})),
        )
            .into_response(),
        Lockout::Mfa => problem(429, message),
        Lockout::Passkey => problem_with_delay(429, message, Some(seconds)),
    };
    r.headers_mut()
        .insert(header::RETRY_AFTER, seconds.to_string().parse().unwrap());
    r
}
pub(crate) fn address(peer: &Peer) -> Option<IpAddr> {
    peer.as_ref()
        .map(|Extension(ConnectInfo(socket))| socket.ip().to_canonical())
}
pub(crate) fn host_operator(ip: Option<IpAddr>, headers: &HeaderMap) -> bool {
    ip.is_some_and(|ip| ip.is_loopback())
        && headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())
            .is_some_and(|a| matches!(a.host(), "localhost" | "127.0.0.1" | "[::1]"))
        && ![
            "forwarded",
            "x-forwarded-for",
            "x-forwarded-host",
            "x-real-ip",
            "cf-connecting-ip",
            "x-forwarded-proto",
        ]
        .iter()
        .any(|h| headers.contains_key(*h))
}
fn recovery() -> bool {
    env::var("OMNIROUTE_DISABLE_MFA")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
}

async fn password_matches(settings: &Settings, password: String) -> Option<bool> {
    if let Some(hash) = settings
        .get("password")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let hash = hash.to_owned();
        return Some(
            tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
                .await
                .unwrap_or(false),
        );
    }
    env::var("INITIAL_PASSWORD")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| bool::from(password.as_bytes().ct_eq(v.as_bytes())))
}

pub async fn login(
    State(app): State<App>,
    peer: Peer,
    headers: HeaderMap,
    Json(data): Json<Value>,
) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    if secret(&app).is_none() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "JWT_SECRET not set");
    }
    let Some(password) = data["password"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 800)
    else {
        return bad("Invalid password payload");
    };
    let settings = match app.store.run(|db| dashboard::values(db, "settings")).await {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let ip = address(&peer);
    let local = host_operator(ip, &headers);
    let budget = app
        .server
        .as_ref()
        .map(|s| s.login_attempts.clone())
        .unwrap_or_default();
    let attempt = match budget.start(
        ip,
        settings.get("bruteForceProtection") != Some(&Value::Bool(false)),
    ) {
        Ok(v) => v,
        Err(s) => return locked(s, Lockout::Password),
    };
    match password_matches(&settings, password.to_owned()).await {
        None => return (StatusCode::FORBIDDEN, Json(json!({"error":"No password configured. Complete onboarding first.","needsSetup":true}))).into_response(),
        Some(false) => {
            if attempt.failure() {
                return locked(900, Lockout::Password);
            }
            return (StatusCode::UNAUTHORIZED, Json(json!({"error":"Invalid password"}))).into_response();
        }
        Some(true) => {}
    }
    let tls = sessions::secure(&headers) || data["https"] == true;
    let credentials = settings.get("password").cloned();
    let native = app.server.is_some();
    let state = app.clone();
    let response = app
        .store
        .run(move |db| {
            let settings = dashboard::values(db, "settings")?;
            if settings.get("password") != credentials.as_ref() {
                return Ok((false, problem(401, "Invalid password.")));
            }
            if native {
                let (_, mode, reason) = passkeys::modes(db, &settings)?;
                if reason == Some("oidc") {
                    return Ok((false, (StatusCode::FORBIDDEN, Json(json!({"error":"Password login is disabled when OIDC is active. Please sign in with OIDC."}))).into_response()));
                }
                if mode == "only" && !local {
                    return Ok((false, (StatusCode::FORBIDDEN, Json(json!({"error":"Password login is disabled. Sign in with a passkey.","passkeyOnly":true}))).into_response()));
                }
            }
            if factor::state(db)?.is_some() && !(local && recovery()) {
                if native {
                    audit(db, "auth.login.mfa_required", true, ip, json!({}))?;
                }
                return Ok((false, sessions::challenge(&state, tls, None)?));
            }
            Ok((true, cookie(&sessions::token(&state, None)?, tls)))
        })
        .await;
    match response {
        Ok((complete, r)) => {
            if complete {
                attempt.success()
            }
            r
        }
        Err(e) => internal(e),
    }
}
