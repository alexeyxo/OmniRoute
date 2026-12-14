use super::*;
pub(super) fn routes() -> Router<App> {
    let mut r = Router::new();
    for path in ["local-corpus", "notion", "obsidian"] {
        r = r.route(
            &format!("/api/settings/{path}"),
            get(endpoint).post(endpoint).delete(endpoint),
        );
    }
    r.route_layer(axum::middleware::from_fn(direct_local))
}
async fn endpoint(
    State(app): State<App>,
    fixture: Option<axum::Extension<AudioFixturePort>>,
    method: Method,
    h: HeaderMap,
    uri: Uri,
    b: Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Unauthorized"})),
        )
            .into_response();
    }
    let path = uri.path().rsplit('/').next().unwrap();
    let data = if method == Method::POST {
        let Ok(data) = serde_json::from_slice::<Value>(&b) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Invalid JSON body"})),
            )
                .into_response();
        };
        data
    } else {
        Value::Null
    };
    let result = if path == "local-corpus" {
        corpus(app, method, data).await
    } else {
        integration(app, method, path == "notion", data, fixture).await
    };
    result.unwrap_or_else(internal)
}
async fn corpus(app: App, m: Method, data: Value) -> Result<Response> {
    let root = if m == Method::POST {
        let Some(input) = data["rootPath"]
            .as_str()
            .map(str::trim)
            .filter(|s| std::path::Path::new(s).is_absolute())
        else {
            return fail(400, "Missing or invalid rootPath");
        };
        let Ok(path) = tokio::fs::canonicalize(input).await else {
            return fail(400, "Local corpus root must be an existing directory");
        };
        if !path.is_dir()
            || path.parent().is_none()
            || path.starts_with(&app.server.as_ref().unwrap().data)
        {
            return fail(400, "Invalid local corpus root");
        }
        json!(path)
    } else {
        Value::Null
    };
    app.store.run(move |db| {
        if m == Method::POST || m == Method::DELETE {
            put(db,"local_corpus","root_path",&root)?;
            if m == Method::DELETE {
                return ok(json!({
                    "configured":false,
                    "message":"Local corpus disconnected. Source files were not modified."
                }));
            }
            return ok(json!({
                "configured":true,"rootPath":root,
                "message":"Local corpus root saved. Content remains on the local filesystem."
            }));
        }
        let root = getv(db,"local_corpus","root_path")?;
        let set = root.is_string();
        ok(json!({"rootPath":root,"configured":set,"status":{
            "configured":set,"source":Value::Null,"indexedFiles":0,"indexedBytes":0,
            "chunks":0,"truncated":false,"lastIndexedAt":null,
            "limits":{"maxFiles":5000,"maxFileBytes":1048576,"maxTotalBytes":67108864,"maxReadLines":400}
        }}))
    }).await
}
async fn integration(
    app: App,
    m: Method,
    notion: bool,
    data: Value,
    fixture: Option<axum::Extension<AudioFixturePort>>,
) -> Result<Response> {
    let (ns, key, title) = if notion {
        ("notion", "integration_token", "Notion")
    } else {
        ("obsidian", "api_key", "Obsidian")
    };
    let default = "http://127.0.0.1:27123";
    if m == Method::POST {
        let Some(token) = data["token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return fail(400, "Missing or invalid token");
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12))
            .build()?;
        let base = data["baseUrl"]
            .as_str()
            .unwrap_or(default)
            .trim_end_matches('/');
        let req = if notion {
            client
                .post(native::fixture_url(
                    "https://api.notion.com/v1/search",
                    &fixture,
                ))
                .header("Notion-Version", "2022-06-28")
                .json(&json!({"query":"test","page_size":1}))
        } else {
            let Ok(url) = reqwest::Url::parse(base) else {
                return fail(400, "Invalid baseUrl");
            };
            if !matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
                || !matches!(url.scheme(), "http" | "https")
                || url.port() == Some(app.server.as_ref().unwrap().port)
            {
                return fail(400, "Obsidian requires a local REST API");
            }
            client.get(format!("{base}/"))
        };
        let accepted = match req.bearer_auth(token).send().await {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.is_ok_and(|v| {
                if notion {
                    v["results"].is_array()
                } else {
                    v["authenticated"] == true
                }
            }),
            _ => false,
        };
        if !accepted {
            return status(
                400,
                json!({"error":"Token validation failed: invalid token","connected":false}),
            );
        }
        let secret = app.shared.as_ref().unwrap().encode(token)?;
        let base = base.to_string();
        return app
            .store
            .run(move |db| {
                let tx = db.unchecked_transaction()?;
                put(&tx, ns, key, &json!(secret))?;
                if !notion {
                    put(&tx, ns, "base_url", &json!(base))?
                }
                tx.commit()?;
                let message = if notion {
                    "Notion integration token saved and validated"
                } else {
                    "Obsidian API token saved and validated"
                };
                ok(json!({"connected":true,"message":message}))
            })
            .await;
    }
    app.store
        .run(move |db| {
            if m == Method::DELETE {
                put(db, ns, key, &Value::Null)?;
                let message = format!("{title} integration disconnected");
                return ok(json!({"connected":false,"message":message}));
            }
            let present = getv(db, ns, key)?.as_str().is_some_and(|t| !t.is_empty());
            let mut v = json!({"connected":present,"hasToken":present});
            if !notion {
                v["baseUrl"] = getv(db, ns, "base_url")?.as_str().unwrap_or(default).into();
                v["vaultPath"] = getv(db, ns, "vault_path")?;
            }
            ok(v)
        })
        .await
}
