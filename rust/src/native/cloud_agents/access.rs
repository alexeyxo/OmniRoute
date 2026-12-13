use super::*;
use std::net::IpAddr;

fn denied(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({"error":{"message":message,"type":"invalid_request"},
        "requestId":uuid::Uuid::new_v4().to_string()})),
    )
        .into_response()
}

async fn authorize(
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

// Never use dashboard cookies on a wildcard or untrusted cross-origin request.
pub(in crate::native) async fn guard(
    app: App,
    req: Request,
    next: Next,
    ip: Option<IpAddr>,
    cross: bool,
) -> Response {
    let origin = req.headers().get(header::ORIGIN).cloned();
    let legacy = env::var("CORS_ORIGIN").unwrap_or_default();
    let all = env::var("CORS_ALLOW_ALL")
        .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1"))
        .unwrap_or_else(|_| legacy.trim() == "*");
    let explicit = origin
        .as_ref()
        .and_then(|o| o.to_str().ok())
        .is_some_and(|o| {
            !o.is_empty()
                && env::var("CORS_ALLOWED_ORIGINS")
                    .unwrap_or_default()
                    .split(',')
                    .chain([legacy.as_str()])
                    .any(|s| {
                        s.trim() != "*"
                            && s.trim()
                                .trim_end_matches('/')
                                .eq_ignore_ascii_case(o.trim_end_matches('/'))
                    })
        });
    let mut res = if req.method() == Method::OPTIONS {
        StatusCode::OK.into_response()
    } else {
        match authorize(
            app,
            req.headers(),
            req.uri().path().to_owned(),
            ip,
            !cross || explicit,
        )
        .await
        {
            Ok(None) => next.run(req).await,
            Ok(Some(r)) => r,
            Err(e) => internal(e),
        }
    };
    let h = res.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization"),
    );
    if explicit || all {
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
        h.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            origin.unwrap_or_else(|| HeaderValue::from_static("*")),
        );
        if explicit {
            h.insert(
                header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
        }
    }
    res
}
