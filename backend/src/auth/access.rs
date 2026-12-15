//! CLI access tokens are separate from dashboard sessions, inference keys and relay tokens.
use super::*;
use axum::{body::Bytes, extract::Path, http::Method};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::{SecondsFormat, Utc};
use native::management::denied;
use sha2::{Digest, Sha256};
mod input;
mod pairing;
pub(crate) mod relay;
pub(super) use pairing::connect;

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}
fn iso(t: chrono::DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn error_json(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}
pub(crate) fn unavailable() -> Response {
    let body = json!({
        "error": {"message":"Service temporarily unavailable", "type":"server_error"},
        "requestId": uuid::Uuid::new_v4().to_string()
    });
    (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
}
fn failure(_: anyhow::Error) -> Response {
    error_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

pub(crate) fn managed(path: &str) -> bool {
    path == "/api/cli/whoami"
        || ["/api/cli/tokens", "/api/relay/tokens"].iter().any(|base| {
            path == *base
                || path
                    .strip_prefix(base)
                    .and_then(|p| p.strip_prefix('/'))
                    .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        })
}
pub(crate) fn bearer(h: &HeaderMap) -> Option<&str> {
    let (scheme, value) = h
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .trim()
        .split_once(char::is_whitespace)?;
    (scheme.eq_ignore_ascii_case("bearer") && value.trim().starts_with("oma_"))
        .then(|| value.trim())
}
// Keep access-token grants explicit. In particular a CLI scope must never
// implicitly authorize inference, secret export or a dashboard session.
pub(crate) fn remote(path: &str, method: &Method) -> bool {
    let read = matches!(*method, Method::GET | Method::HEAD);
    match path {
        "/api/pricing" | "/api/pricing/defaults" | "/api/pricing/models" => read,
        "/api/combos" => read || *method == Method::POST,
        "/api/combos/reorder" => *method == Method::POST,
        _ => {
            path.strip_prefix("/api/combos/")
                .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
                && (read || matches!(*method, Method::PUT | Method::PATCH | Method::DELETE))
        }
    }
}
pub(crate) fn required(path: &str, method: &Method) -> &'static str {
    if path.starts_with("/api/cli/tokens") {
        return "admin";
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        "read"
    } else {
        "write"
    }
}
fn rank(scope: &str) -> u8 {
    match scope {
        "admin" => 3,
        "write" => 2,
        "read" => 1,
        _ => 0,
    }
}
const FIELDS: &str = "id, name,
    CASE WHEN scope IN ('admin','write') THEN scope ELSE 'read' END AS scope,
    token_prefix AS tokenPrefix, created_at AS createdAt, last_used_at AS lastUsedAt,
    expires_at AS expiresAt, revoked_at AS revokedAt";

fn verify(db: &Connection, hash: &str) -> Result<Option<Value>> {
    let mut row = db
        .query_row(
            &format!(
                "SELECT {FIELDS} FROM cli_access_tokens WHERE token_hash=? AND revoked_at IS NULL"
            ),
            [hash],
            |r| admin::row_value(r, true),
        )
        .optional()?;
    let Some(record) = row.as_mut() else {
        return Ok(None);
    };
    let now = Utc::now();
    if let Some(exp) = record["expiresAt"].as_str()
        && chrono::DateTime::parse_from_rfc3339(exp).map_or(true, |t| t <= now)
    {
        return Ok(None);
    }
    let fresh = record["lastUsedAt"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|t| now.signed_duration_since(t).num_seconds() < 60);
    if !fresh {
        let stamp = iso(now);
        db.execute(
            "UPDATE cli_access_tokens SET last_used_at=? WHERE token_hash=? AND revoked_at IS NULL",
            params![stamp, hash],
        )?;
        record["lastUsedAt"] = json!(stamp);
    }
    Ok(row)
}

pub(crate) async fn authorize(
    app: &App,
    token: &str,
    need: &'static str,
) -> Result<Option<Response>> {
    let hash = digest(token);
    app.store
        .run(move |db| {
            let Some(record) = verify(db, &hash)? else {
                return Ok(Some(denied(
                    StatusCode::UNAUTHORIZED,
                    "Invalid or expired access token",
                )));
            };
            let have = record["scope"].as_str().unwrap_or_default();
            Ok((rank(have) < rank(need)).then(|| {
                denied(
                    StatusCode::FORBIDDEN,
                    &format!("Access token scope '{have}' is insufficient; '{need}' required."),
                )
            }))
        })
        .await
}
pub(super) async fn whoami(State(app): State<App>, headers: HeaderMap) -> Response {
    let hash = bearer(&headers).map(digest);
    app.store
        .run(move |db| {
            if let Some(hash) = hash
                && let Some(mut record) = verify(db, &hash)?
            {
                let obj = record.as_object_mut().unwrap();
                obj.remove("tokenPrefix");
                obj.remove("revokedAt");
                record["authenticated"] = json!(true);
                record["viaAccessToken"] = json!(true);
                return Ok(reply(record));
            }
            Ok(reply(
                json!({"authenticated":true,"viaAccessToken":false,"scope":null}),
            ))
        })
        .await
        .unwrap_or_else(failure)
}
pub(super) async fn list(State(app): State<App>) -> Response {
    app.store
        .run(|db| {
            let mut stmt = db.prepare(&format!(
                "SELECT {FIELDS} FROM cli_access_tokens ORDER BY created_at DESC"
            ))?;
            let tokens = stmt
                .query_map([], |r| admin::row_value(r, true))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(reply(json!({"tokens":tokens})))
        })
        .await
        .unwrap_or_else(failure)
}

fn create(db: &Connection, v: &Value, pairing: bool) -> Result<Value> {
    let scope = v["scope"]
        .as_str()
        .unwrap_or(if pairing { "admin" } else { "read" });
    let name = v["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("remote-cli");
    let token = format!("oma_live_{}", B64.encode(rand::random::<[u8; 32]>()));
    let prefix = &token[..15];
    let id = format!("tok_{}", uuid::Uuid::new_v4());
    let now = Utc::now();
    let created = iso(now);
    let expires = v["expiresInDays"]
        .as_i64()
        .map(|days| iso(now + chrono::TimeDelta::days(days)));
    db.execute(
        "INSERT INTO cli_access_tokens(id,token_hash,token_prefix,name,scope,created_at,expires_at)
         VALUES(?,?,?,?,?,?,?)",
        params![id, digest(&token), prefix, name, scope, created, expires],
    )?;
    let mut out =
        json!({"success":true,"token":token,"id":id,"name":name,"scope":scope,"expiresAt":expires});
    if !pairing {
        out["createdAt"] = json!(created);
        out["tokenPrefix"] = json!(prefix);
    }
    Ok(out)
}
pub(super) async fn mint(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Response {
    let data = match input::parse(&body, input::Kind::Cli) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if data["scope"] == "admin" && !valid(&app, &headers) {
        return denied(
            StatusCode::FORBIDDEN,
            "Admin-scoped access tokens can only be created from the dashboard or the local CLI.",
        );
    }
    app.store
        .run(move |db| Ok(reply(create(db, &data, false)?)))
        .await
        .unwrap_or_else(failure)
}

pub(super) async fn revoke(State(app): State<App>, Path(id): Path<String>) -> Response {
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let matches = tx
                .prepare(
                    "SELECT id, revoked_at IS NOT NULL FROM cli_access_tokens
             WHERE id = ?1 OR token_prefix = ?1",
                )?
                .query_map([&id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            // An exact ID wins. A prefix must identify a single live token.
            let mut live = matches.iter().filter(|(_, revoked)| !*revoked);
            let target = if let Some(exact) = matches.iter().find(|(key, _)| key == &id) {
                Some(exact)
            } else if let Some(single) = live.next() {
                if live.next().is_some() {
                    return Ok(error_json(
                        StatusCode::CONFLICT,
                        "Token prefix matches more than one token",
                    ));
                }
                Some(single)
            } else if matches.len() == 1 {
                matches.first()
            } else {
                None
            };
            let Some((key, revoked)) = target else {
                return Ok(error_json(StatusCode::NOT_FOUND, "Token not found"));
            };
            if !revoked {
                tx.execute(
                    "UPDATE cli_access_tokens SET revoked_at=? WHERE id=? AND revoked_at IS NULL",
                    params![iso(Utc::now()), key],
                )?;
            }
            tx.commit()?;
            Ok(reply(
                json!({"success": true, "id": id, "alreadyRevoked": revoked}),
            ))
        })
        .await
        .unwrap_or_else(failure)
}
