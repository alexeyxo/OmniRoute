use super::*;
use uuid::Uuid;
const AUD: &str = "omniroute:dashboard-mfa-pending";
const PENDING: &str = "omniroute_mfa_pending";

pub(super) fn secure(headers: &HeaderMap) -> bool {
    env::var("AUTH_COOKIE_SECURE").as_deref() == Ok("true")
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("https"))
}
pub(super) fn cookie_value<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get("cookie")?.to_str().ok()?.split(';').find_map(|s| {
        let (k, v) = s.trim().split_once('=')?;
        (k == name && !v.is_empty()).then_some(v)
    })
}
fn signed(app: &App, mut claims: Value, ttl: u64) -> Result<String> {
    let now = routing::timestamp();
    claims["iat"] = json!(now);
    claims["exp"] = json!(now + ttl);
    claims["jti"] = json!(Uuid::new_v4().to_string());
    let key = secret(app).ok_or_else(|| anyhow::anyhow!("Missing JWT secret"))?;
    Ok(encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(key.as_bytes()),
    )?)
}
pub(super) fn token(app: &App, passkey: Option<&str>) -> Result<String> {
    let mut claims = json!({"authenticated":true});
    if let Some(id) = passkey {
        claims["passkeyId"] = json!(id);
    }
    signed(app, claims, 30 * 86400)
}

fn pending_cookie(token: &str, tls: bool) -> HeaderValue {
    let flags = if tls { "; Secure" } else { "" };
    let ttl = if token.is_empty() { 0 } else { 300 };
    format!(
        "{PENDING}={token}; Path=/api/auth/mfa; HttpOnly; SameSite=Strict; Max-Age={ttl}{flags}"
    )
    .parse()
    .unwrap()
}
pub(super) fn challenge(app: &App, tls: bool, passkey: Option<&str>) -> Result<Response> {
    let mut claims = json!({"aud":AUD,"mfaPending":true});
    if let Some(id) = passkey {
        claims["passkeyId"] = json!(id);
    }
    let jwt = signed(app, claims, 300)?;
    let mut response = reply(json!({"success":false,"mfaRequired":true}));
    response
        .headers_mut()
        .insert(SET_COOKIE, pending_cookie(&jwt, tls));
    Ok(response)
}
pub(super) fn clear_pending(response: &mut Response, tls: bool) {
    response
        .headers_mut()
        .append(SET_COOKIE, pending_cookie("", tls));
}
pub(super) fn finish(app: &App, pending: &Value, tls: bool, body: Value) -> Result<Response> {
    let jwt = token(app, pending["passkeyId"].as_str())?;
    let mut r = reply(body);
    r.headers_mut()
        .append(SET_COOKIE, session_header(&jwt, tls));
    clear_pending(&mut r, tls);
    Ok(r)
}
pub(super) fn claims(app: &App, h: &HeaderMap, pending: bool) -> Option<Value> {
    let cookie = cookie_value(h, if pending { PENDING } else { "auth_token" })?;
    let key = secret(app)?;
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    if pending {
        validation.set_audience(&[AUD])
    }
    let data = decode::<Value>(
        cookie,
        &DecodingKey::from_secret(key.as_bytes()),
        &validation,
    )
    .ok()?
    .claims;
    if pending {
        if data["mfaPending"] != true || data["authenticated"] == true {
            return None;
        }
    } else if data["authenticated"] != true {
        return None;
    }
    Some(data)
}
pub(super) fn active(db: &Connection, claims: &Value) -> Result<bool> {
    let mut stmt = db.prepare_cached("SELECT key,value FROM key_value WHERE namespace='settings' AND key IN ('sessionsValidAfter','revokedDashboardSessions')")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let v: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        match row.get::<_, String>(0)?.as_str() {
            "sessionsValidAfter"
                if claims["iat"].as_u64().unwrap_or(0) < v.as_u64().unwrap_or(0) =>
            {
                return Ok(false);
            }
            "revokedDashboardSessions"
                if claims["jti"].is_string()
                    && v.as_array()
                        .is_some_and(|a| a.iter().any(|x| x["jti"] == claims["jti"])) =>
            {
                return Ok(false);
            }
            _ => {}
        }
    }
    if let Some(id) = claims["passkeyId"].as_str().filter(|s| !s.is_empty()) {
        return Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM passkeys WHERE id=?)",
            [id],
            |r| r.get(0),
        )?);
    }
    Ok(true)
}

// Downstream handlers share auth::valid. Discard revoked credentials before
// dispatch so they cannot be accepted by any of those handlers.
pub(crate) async fn screen(app: &App, req: &mut Request) {
    if let Some(data) = claims(app, req.headers(), false)
        && !app
            .store
            .read(move |db| active(db, &data))
            .await
            .unwrap_or(false)
    {
        req.headers_mut().remove(axum::http::header::COOKIE);
    }
}

// Persist logout in the same bounded revocation list read by TypeScript.
// The caller holds the database transaction across read, prune and write.
pub(super) fn revoke(db: &Connection, claims: &Value) -> Result<()> {
    let Some(jti) = claims["jti"].as_str().filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    let settings = dashboard::values(db, "settings")?;
    let mut revoked = settings
        .get("revokedDashboardSessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let now = routing::timestamp();
    revoked.retain(|v| {
        v["jti"].is_string() && v["jti"] != jti && v["exp"].as_u64().is_some_and(|t| t > now)
    });
    revoked.push(json!({"jti":jti,"exp":claims["exp"]}));
    revoked.drain(..revoked.len().saturating_sub(500));
    native::put(
        db,
        "settings",
        "revokedDashboardSessions",
        &Value::Array(revoked),
    )?;
    let revision = settings
        .get("_settingsRevision")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    native::put(
        db,
        "settings",
        "_settingsRevision",
        &json!(revision.saturating_add(1)),
    )
}
