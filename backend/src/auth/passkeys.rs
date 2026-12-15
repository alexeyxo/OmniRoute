//! Session-only management of already registered WebAuthn credentials.
use super::*;
use axum::{extract::Path, http::Method};
const LAST_REMOTE: &str = "The last passkey registered on a non-localhost domain cannot be removed while passkey-only login is enabled.";
fn mode(settings: &Settings) -> &'static str {
    match settings.get("passkeyMode").and_then(Value::as_str) {
        Some("on") => "on",
        Some("only") => "only",
        _ => "off",
    }
}
pub(crate) fn remote_count(db: &Connection) -> Result<usize> {
    Ok(db.query_row(
        "SELECT COUNT(*) FROM passkeys WHERE rp_id <> 'localhost' AND rp_id NOT LIKE '%.localhost'",
        [],
        |r| r.get(0),
    )?)
}
pub(crate) fn modes(
    db: &Connection,
    settings: &Settings,
) -> Result<(&'static str, &'static str, Option<&'static str>)> {
    let saved = mode(settings);
    if settings.get("oidcEnabled") == Some(&Value::Bool(true))
        && (settings.get("oidcDisablePasswordLogin") == Some(&Value::Bool(true))
            || flags::enabled(db, "OMNIROUTE_OIDC_DISABLE_PASSWORD_LOGIN", false)?
            || env::var("OMNIROUTE_OIDC_DISABLE_PASSWORD_LOGIN").as_deref() == Ok("true")
            || env::var("OIDC_DISABLE_PASSWORD_LOGIN").as_deref() == Ok("true"))
    {
        return Ok((saved, "off", Some("oidc")));
    }
    let override_mode = env::var("PASSKEY_MODE_OVERRIDE").unwrap_or_default();
    let (effective, reason) = match (saved, override_mode.trim()) {
        ("only" | "on", "off") => ("off", Some("override")),
        ("only", "on") => ("on", Some("override")),
        ("only", _) if remote_count(db)? == 0 => ("on", Some("no-remote-passkey")),
        _ => (saved, None),
    };
    Ok((saved, effective, reason))
}
fn session(app: &App, h: &HeaderMap) -> bool {
    sessions::claims(app, h, false)
        .is_some_and(|v| v["jti"].as_str().is_some_and(|s| !s.is_empty()))
}
pub(crate) fn available(db: &Connection, mode: &str) -> Result<bool> {
    Ok(mode != "off"
        && db.query_row("SELECT EXISTS(SELECT 1 FROM passkeys)", [], |r| {
            r.get::<_, bool>(0)
        })?)
}
pub(super) fn clean_name(name: &str) -> String {
    let raw: String = name.chars().filter(|c| !c.is_ascii_control()).collect();
    let clean = raw.trim();
    if clean.is_empty() {
        "Passkey".into()
    } else {
        clean.to_owned()
    }
}
pub(super) fn read(db: &Connection, id: Option<&str>) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT id,name,rp_id,device_type,backed_up,created_at,last_used_at
        FROM passkeys WHERE ?1 IS NULL OR id=?1 ORDER BY created_at",
    )?;
    Ok(query
        .query_map([id], |r| {
            let text = |i| r.get::<_, String>(i);
            Ok(json!({"id":text(0)?,"name":text(1)?,"rpId":text(2)?,
            "deviceType":if text(3)?=="multiDevice"{"multiDevice"}else{"singleDevice"},
            "backedUp":r.get::<_,i64>(4)?==1,"createdAt":text(5)?,"lastUsedAt":r.get::<_,Option<String>>(6)?}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}
pub(super) async fn list(State(app): State<App>, headers: HeaderMap) -> Response {
    if !session(&app, &headers) {
        return problem(401, "Sign in to manage passkeys.");
    }
    app.store
        .run(|db| {
            let (mode, effective, reason) = modes(db, &dashboard::values(db, "settings")?)?;
            Ok(reply(json!({"mode":mode,"effectiveMode":effective,"reason":reason,"max":20,"passkeys":read(db,None)?})))
        })
        .await
        .unwrap_or_else(failed)
}
pub(super) async fn change(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    method: Method,
    body: axum::body::Bytes,
) -> Response {
    if !session(&app, &headers) {
        return problem(401, "Sign in to manage passkeys.");
    }
    if !(1..=1024).contains(&id.len())
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return problem(400, "Invalid passkey id.");
    }
    let name = if method == Method::PATCH {
        let v = if body.iter().all(u8::is_ascii_whitespace) {
            Value::Null
        } else if let Ok(v) = serde_json::from_slice(&body) {
            v
        } else {
            return problem(400, "Invalid JSON body");
        };
        let Some(name) = v["name"]
            .as_str()
            .filter(|s| s.encode_utf16().count() <= 64)
        else {
            return problem(400, "Invalid passkey name.");
        };
        Some(clean_name(name))
    } else {
        None
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let Some(row) = read(&tx, Some(&id))?.pop() else {
                return Ok(problem(404, "Passkey not found."));
            };
            let result = if let Some(name) = name {
                tx.execute("UPDATE passkeys SET name=? WHERE id=?", params![name, id])?;
                json!({"passkey":read(&tx,Some(&id))?.pop()})
            } else {
                let host = row["rpId"].as_str().unwrap().trim().to_lowercase();
                if !host.is_empty()
                    && host != "localhost"
                    && !host.ends_with(".localhost")
                    && mode(&dashboard::values(&tx, "settings")?) == "only"
                    && remote_count(&tx)? <= 1
                {
                    return Ok(problem(409, LAST_REMOTE));
                }
                tx.execute("DELETE FROM passkeys WHERE id=?", [&id])?;
                audit(
                    &tx,
                    "auth.passkey.delete",
                    true,
                    None,
                    json!({"passkeyId":id,"rpId":row["rpId"]}),
                )?;
                json!({"success":true})
            };
            tx.commit()?;
            Ok(reply(result))
        })
        .await
        .unwrap_or_else(failed)
}
