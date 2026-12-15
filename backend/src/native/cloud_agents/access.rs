use super::*;
use std::net::IpAddr;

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
        match management::authorize(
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
