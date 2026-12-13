use super::*;
use std::net::IpAddr;

pub(crate) fn denied(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({"error":{"message":message,"type":"invalid_request"},
        "requestId":uuid::Uuid::new_v4().to_string()})),
    )
        .into_response()
}

pub(super) async fn authorize(
    app: App,
    headers: &axum::http::HeaderMap,
    path: String,
    ip: Option<IpAddr>,
    session_allowed: bool,
) -> Result<Option<Response>> {
    if session_allowed && auth::valid(&app, headers) {
        return Ok(None);
    }
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key")?.to_str().ok())
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let master = app
        .key
        .as_ref()
        .zip(token.as_ref())
        .is_some_and(|(k, t)| bool::from(k.as_bytes().ct_eq(t.as_bytes())));
    app.store
        .run(move |db| {
            let settings = dashboard::values(db, "settings")?;
            if master
                || session_allowed
                    && (initial(&settings)
                        || settings.get("requireLogin") == Some(&Value::Bool(false)))
            {
                return Ok(None);
            }
            let Some(key) = token else {
                return Ok(Some(denied(
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                )));
            };
            let Ok(policy) = keys::authorize_client(db, key, None, false, false, (ip, &path))?
            else {
                return Ok(Some(denied(
                    StatusCode::FORBIDDEN,
                    "Invalid management token",
                )));
            };
            let scopes: Option<String> = db
                .query_row(
                    "SELECT scopes FROM api_keys WHERE id=? AND is_active=1",
                    [policy.id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let allowed = scopes
                .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                .is_some_and(|s| s.iter().any(|v| matches!(v.as_str(), "manage" | "admin")));
            Ok((!allowed).then(|| {
                denied(
                    StatusCode::FORBIDDEN,
                    "API key lacks 'manage' scope. Enable it in the API Keys dashboard.",
                )
            }))
        })
        .await
}
