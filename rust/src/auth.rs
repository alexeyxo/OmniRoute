// The dashboard and Rust share the existing HS256 session cookie format.
use super::*;
use axum::http::{HeaderMap, header::SET_COOKIE};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct Session {
    authenticated: bool,
    exp: u64,
}
fn secret(app: &App) -> Option<String> {
    if let Some(s) = &app.server {
        return Some(s.jwt.clone());
    }
    env::var("JWT_SECRET").ok().filter(|s| !s.is_empty())
}
fn cookie(token: &str, https: bool) -> Response {
    let secure = if https || env::var("AUTH_COOKIE_SECURE").as_deref() == Ok("true") {
        "; Secure"
    } else {
        ""
    };
    let clear = if token.is_empty() { "; Max-Age=0" } else { "" };
    let value = format!("auth_token={token}; Path=/; HttpOnly; SameSite=Lax{secure}{clear}");
    ([(SET_COOKIE, value)], Json(json!({"success":true}))).into_response()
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
        decode::<Session>(
            token,
            &DecodingKey::from_secret(key.as_bytes()),
            &validation,
        )
        .is_ok_and(|v| v.claims.authenticated)
    });
    Json(json!({"authenticated":authenticated})).into_response()
}
pub async fn logout(State(app): State<App>) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    cookie("", false)
}
pub async fn login(State(app): State<App>, Json(data): Json<Value>) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    let Some(key) = secret(&app) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "JWT_SECRET not set");
    };
    let Some(password) = data["password"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 800)
    else {
        return bad("Invalid password payload");
    };
    let hash = match app
        .store
        .run(|db| Ok(dashboard::values(db, "settings")?.remove("password")))
        .await
    {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let valid = if let Some(hash) = hash
        .and_then(|s| s.as_str().map(String::from))
        .filter(|s| !s.is_empty())
    {
        let password = password.to_owned();
        tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
            .await
            .unwrap_or(false)
    } else if let Ok(initial) = env::var("INITIAL_PASSWORD")
        && !initial.is_empty()
    {
        bool::from(password.as_bytes().ct_eq(initial.as_bytes()))
    } else {
        return (StatusCode::FORBIDDEN,Json(json!({"error":"No password configured. Complete onboarding first.","needsSetup":true}))).into_response();
    };
    if !valid {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Invalid password"})),
        )
            .into_response();
    }
    let claims = Session {
        authenticated: true,
        exp: routing::timestamp() + 30 * 86400,
    };
    match encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(key.as_bytes()),
    ) {
        Ok(token) => cookie(&token, data["https"] == true),
        Err(e) => internal(e.into()),
    }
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
    let Some(token) = session_cookie(headers) else {
        return false;
    };
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    secret(app).is_some_and(|key| {
        decode::<Session>(
            token,
            &DecodingKey::from_secret(key.as_bytes()),
            &validation,
        )
        .is_ok_and(|v| v.claims.authenticated)
    })
}
pub fn issue(app: &App) -> Response {
    let key = secret(app).unwrap();
    let claims = Session {
        authenticated: true,
        exp: routing::timestamp() + 30 * 86400,
    };
    match encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(key.as_bytes()),
    ) {
        Ok(token) => cookie(&token, false),
        Err(e) => internal(e.into()),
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
