use super::*;
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query},
};
pub(super) fn routes() -> Router<App> {
    let mut r = Router::new()
        .route("/api/services/9router/models", get(models))
        .route(
            "/api/services/dario/admin/accounts",
            get(dario).delete(dario),
        )
        .route(
            "/api/services/dario/admin/import-from-omniroute",
            get(dario_candidates),
        )
        .route("/api/services/dario/admin/login-start", post(dario))
        .route("/api/services/dario/admin/login-complete", post(dario));
    for p in [
        "/dashboard/providers/services/{name}/embed",
        "/dashboard/providers/services/{name}/embed/",
        "/dashboard/providers/services/{name}/embed/{*path}",
    ] {
        r = r.route(
            p,
            get(embed)
                .post(embed)
                .patch(embed)
                .put(embed)
                .delete(embed)
                .options(embed)
                .head(embed),
        );
    }
    r
}
async fn local(
    app: &App,
    index: usize,
    method: Method,
    path: &str,
    headers: HeaderMap,
    body: Bytes,
) -> Result<reqwest::Response> {
    let spec = &SERVICES[index];
    let mut slot = app.server.as_ref().unwrap().services.slots[index]
        .lock()
        .await;
    slot.reap()?;
    ensure!(slot.running(), "Service stopped");
    let url = format!("http://127.0.0.1:{}{}", spec.port(), path);
    let mut req = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?
        .request(method, url)
        .headers(headers);
    if !spec.prefix.is_empty() {
        req = req.bearer_auth(secret(app, spec, false).await?)
    }
    Ok(req.body(body).send().await?)
}
async fn embed(
    State(app): State<App>,
    Path(p): Path<BTreeMap<String, String>>,
    method: Method,
    h: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let name = &p["name"];
    let unknown = || {
        service_error(
            StatusCode::NOT_FOUND,
            &format!("Service '{name}' not found."),
        )
    };
    let Some(index) = SERVICES.iter().position(|s| s.id == name) else {
        return unknown();
    };
    let prefix = format!("/dashboard/providers/services/{name}/embed");
    let path = uri.path().strip_prefix(&prefix).unwrap_or_default();
    let path = format!(
        "{}{}",
        if path.is_empty() { "/" } else { path },
        uri.query().map(|q| format!("?{q}")).unwrap_or_default()
    );
    if p.get("path").is_some_and(|s| {
        s.split('/')
            .any(|v| matches!(v, "." | "..") || v.contains('\\'))
    }) {
        return bad("Invalid path");
    }
    {
        let slot = app.server.as_ref().unwrap().services.slots[index]
            .lock()
            .await;
        if !slot.seen {
            return unknown();
        }
        if !slot.running() {
            return service_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!(
                    "Service '{name}' is not running (state: {}).",
                    slot.view(&SERVICES[index])["state"].as_str().unwrap()
                ),
            );
        }
    }
    let mut headers = HeaderMap::new();
    for k in [
        "accept",
        "accept-language",
        "content-type",
        "if-none-match",
        "if-modified-since",
        "range",
        "user-agent",
        "last-event-id",
    ] {
        if let Some(v) = h.get(k) {
            headers.insert(k, v.clone());
        }
    }
    let Ok(up) = local(&app, index, method, &path, headers, body).await else {
        return service_error(StatusCode::BAD_GATEWAY, "Proxy error: fetch failed");
    };
    let mut out = Response::builder()
        .status(up.status())
        .header("cache-control", "no-store");
    for key in [
        "content-type",
        "content-language",
        "etag",
        "last-modified",
        "content-range",
        "content-disposition",
        "accept-ranges",
    ] {
        if let Some(v) = up.headers().get(key) {
            out = out.header(key, v);
        }
    }
    if let Some(redirect) = up
        .headers()
        .get("location")
        .and_then(|s| s.to_str().ok())
        .filter(|s| s.starts_with('/') && !s.starts_with("//"))
    {
        out = out.header("location", format!("{prefix}{redirect}"))
    }
    let html = up
        .headers()
        .get("content-type")
        .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    let body = if html {
        let Ok(mut text) = up.text().await else {
            return error(StatusCode::BAD_GATEWAY, "Invalid response");
        };
        for attr in ["href", "src", "action"] {
            for quote in ["\"", "'"] {
                let needle = format!("{attr}={quote}/");
                text = text.replace(&needle, &format!("{attr}={quote}{prefix}/"));
            }
        }
        out = out.header(
            "content-security-policy",
            "sandbox allow-forms allow-scripts; base-uri 'none'; frame-ancestors 'self'",
        );
        Body::from(text)
    } else {
        Body::from_stream(up.bytes_stream())
    };
    out.body(body).unwrap()
}
async fn dario(
    State(app): State<App>,
    h: HeaderMap,
    method: Method,
    uri: Uri,
    Query(q): Query<BTreeMap<String, String>>,
    b: Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let data = if b.is_empty() {
        json!({})
    } else if let Ok(v) = serde_json::from_slice::<Value>(&b) {
        v
    } else {
        return service_error(StatusCode::BAD_REQUEST, "Invalid JSON body");
    };
    let alias = data["alias"].as_str().unwrap_or_default().trim();
    let (path, payload) = if method == Method::DELETE {
        let Some(alias) = q
            .get("alias")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .or(Some(alias).filter(|s| !s.is_empty()))
        else {
            return service_error(
                StatusCode::BAD_REQUEST,
                "alias required (?alias= or JSON body)",
            );
        };
        if matches!(alias, "." | "..") {
            return bad("Invalid alias");
        }
        (
            format!(
                "/admin/accounts/{}",
                url::form_urlencoded::byte_serialize(alias.as_bytes())
                    .collect::<String>()
                    .replace('+', "%20")
            ),
            None,
        )
    } else if uri.path().ends_with("login-start") {
        (
            "/admin/login/start".into(),
            Some(if alias.is_empty() {
                json!({})
            } else {
                json!({"alias":alias})
            }),
        )
    } else if uri.path().ends_with("login-complete") {
        if !(1..=200).contains(&alias.len())
            || !data["code"]
                .as_str()
                .is_some_and(|c| (1..=4000).contains(&c.len()))
        {
            return bad("Invalid alias or code");
        }
        (
            "/admin/login/complete".into(),
            Some(json!({"alias":alias,"code":data["code"]})),
        )
    } else {
        ("/admin/accounts".into(), None)
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let Ok(r) = local(
        &app,
        3,
        method,
        &path,
        headers,
        payload
            .map(|v| Bytes::from(v.to_string()))
            .unwrap_or_default(),
    )
    .await
    else {
        return (
            StatusCode::CONFLICT,
            Json(
                json!({"error":"Dario admin token unavailable — is Dario installed and started?"}),
            ),
        )
            .into_response();
    };
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    (
        status,
        Json(if text.is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({"error":text}))
        }),
    )
        .into_response()
}
async fn models(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let mut updated = None;
    if q.get("refresh").is_some_and(|v| v == "true")
        && let Ok(r) = local(
            &app,
            0,
            Method::GET,
            "/v1/models",
            HeaderMap::new(),
            Bytes::new(),
        )
        .await
        && r.status().is_success()
        && let Ok(data) = r.json::<Value>().await
    {
        updated = data["data"].as_array().cloned();
    }
    let result = app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let old = dashboard::values(&tx, "serviceModels")?
                .remove("9router")
                .unwrap_or(json!([]));
            let data = if let Some(models) = updated {
                let mut items: Vec<_> = models
                    .into_iter()
                    .filter_map(|mut m| {
                        let id = m["id"].as_str()?;
                        if !id.starts_with("9router/") {
                            m["id"] = format!("9router/{id}").into();
                        }
                        m["available"] = true.into();
                        Some(m)
                    })
                    .collect();
                for mut m in old.as_array().cloned().unwrap_or_default() {
                    if !items.iter().any(|a| a["id"] == m["id"]) {
                        m["available"] = false.into();
                        items.push(m);
                    }
                }
                let v = json!(items);
                put(&tx, "serviceModels", "9router", &v)?;
                tx.execute(
                    "UPDATE version_manager SET last_sync_at=datetime('now') WHERE tool='9router'",
                    [],
                )?;
                v
            } else {
                old
            };
            tx.commit()?;
            Ok(json!({"data":data}))
        })
        .await;
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}

async fn dario_candidates(State(app): State<App>, h: HeaderMap) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    app.store
        .run(|db| {
            // Only eligibility metadata belongs in the dashboard picker.
            let sql = "SELECT id,coalesce(nullif(name,''),nullif(email,''),id),
                   nullif(email,''),provider_specific_data FROM provider_connections
                   WHERE provider='claude' AND auth_type='oauth' AND is_active=1
                   AND length(access_token)>0 AND length(refresh_token)>0
                   ORDER BY priority,updated_at DESC";
            let mut stmt = db.prepare(sql)?;
            let eligible = stmt
                .query_map([], |r| {
                    let psd = r
                        .get::<_, Option<String>>(3)?
                        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                        .unwrap_or_default();
                    let field = |k: &str| psd[k].as_str().filter(|s| !s.is_empty());
                    Ok(json!({
                        "id": r.get::<_,String>(0)?,
                        "name": r.get::<_,String>(1)?,
                        "email": r.get::<_,Option<String>>(2)?,
                        "organizationType": field("organizationType"),
                        "organizationRateLimitTier": field("organizationRateLimitTier")
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Json(json!({"connections":eligible})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
