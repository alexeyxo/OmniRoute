use super::*;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/a2a/tasks", post(delegate))
        .route("/api/conductor/fleet", get(handle))
        .route("/api/conductor/ask", post(handle))
        .route("/api/conductor/tasks", post(handle))
        .route("/api/conductor/tasks/{id}", get(handle))
        .route("/api/conductor/tasks/{id}/cancel", post(handle))
}
fn task(t: &Value, detail: bool) -> Option<Value> {
    let mut out = json!({"id":t["id"].as_str()?,"status":t["status"].as_str()?,"mode":t["mode"].as_str().unwrap_or("solo"),"repo":t["repo"]["url"],"runner":t["assigned_runner"],"summary":t["manifest"]["summary"],"branch":t["manifest"]["branch"],"error":t["manifest"]["error"],"updated_at":t["updated_at"]});
    if detail {
        out.as_object_mut()?.extend(json!({"prompt":t["spec"]["prompt"],"base_ref":t["repo"]["base_ref"],"tests":t["manifest"]["tests"],"council":t["council"],"created_at":t["created_at"],"cli":t["requirements"]["cli"],"model":t["requirements"]["model"]}).as_object()?.clone());
    }
    Some(out)
}
fn fleet(r: &Value, t: &Value) -> Option<Value> {
    let runners=r.as_array()?.iter().map(|r|{let c=r["capabilities"].as_object()?;
 let clis=c.get("clis").and_then(Value::as_array).into_iter().flatten().map(|x|x["profile"].as_str()).collect::<Option<Vec<_>>>()?;
 Some(json!({"id":r["id"].as_str()?,"name":c.get("name").and_then(Value::as_str).unwrap_or("?"),"clis":clis,"online":r["online"]!=false,"draining":r["draining"]==true}))}).collect::<Option<Vec<_>>>()?;
    let tasks = t
        .as_array()?
        .iter()
        .map(|x| task(x, false))
        .collect::<Option<Vec<_>>>()?;
    Some(json!({"offline":false,"runners":runners,"tasks":tasks}))
}
fn var(name: &str) -> String {
    env::var(name).unwrap_or_default().trim().to_owned()
}
async fn send(path: &str, body: Option<Value>) -> (u16, Value) {
    let mut base = var("CONDUCTOR_HUB_URL");
    if path == "/ask" {
        base = var("CONDUCTOR_SPOKESPERSON_URL");
        if base.is_empty() {
            base = "http://127.0.0.1:7920".into();
        }
    }
    let mut token = var("CONDUCTOR_HUB_TOKEN");
    let alt = var("CONDUCTOR_ORCHESTRATOR_TOKEN");
    if path == "/v1/tasks" && body.is_some() && !alt.is_empty() {
        token = alt;
    }
    let Ok(c) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
    else {
        return (503, Value::Null);
    };
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let req = match body {
        Some(Value::Null) => c.post(url),
        Some(v) => c.post(url).json(&v),
        None => c.get(url),
    };
    let Ok(r) = req.bearer_auth(token).send().await else {
        return (503, Value::Null);
    };
    if !r.status().is_success() {
        return (r.status().as_u16(), Value::Null);
    }
    (r.status().as_u16(), r.json().await.unwrap_or_default())
}
async fn handle(
    State(app): State<App>,
    h: HeaderMap,
    uri: Uri,
    Path(params): Path<Params>,
    b: Bytes,
) -> Response {
    let err = |n, msg: &str| {
        management::denied(
            StatusCode::from_u16(n).unwrap_or(StatusCode::BAD_GATEWAY),
            msg,
        )
    };
    if !auth::valid(&app, &h) {
        return err(401, "Authentication required");
    }
    let path = uri.path();
    if path.ends_with("/fleet") {
        let ((_, r), (_, t)) = tokio::join!(send("/v1/runners", None), send("/v1/tasks", None));
        return Json(
            fleet(&r, &t).unwrap_or_else(|| json!({"offline":true,"runners":[],"tasks":[]})),
        )
        .into_response();
    }
    if let Some(id) = params.get("id") {
        let route = format!(
            "/v1/tasks/{}",
            url::form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>()
        );
        if path.ends_with("/cancel") {
            let (n, _) = send(&format!("{route}/cancel"), Some(Value::Null)).await;
            if (200..300).contains(&n) {
                return Json(json!({"ok":true})).into_response();
            }
            return err(
                n,
                &format!("Conductor hub refused the cancellation (HTTP {n})"),
            );
        }
        return task(&send(&route, None).await.1, true)
            .map(|x| Json(x).into_response())
            .unwrap_or_else(|| err(404, "Conductor task not found (or hub offline)"));
    }
    let Ok(v) = serde_json::from_slice::<Value>(&b) else {
        return err(400, "Invalid JSON body");
    };
    if path.ends_with("/ask") {
        if !v["message"]
            .as_str()
            .is_some_and(|s| (1..=4000).contains(&s.encode_utf16().count()))
        {
            return err(400, "Body must be { message: string (1-4000 chars) }");
        }
        let (_, r) = send("/ask", Some(json!({"message":v["message"]}))).await;
        if !r["text"].is_string() {
            return err(503, "Faro (spokesperson) is offline or refused the request");
        }
        return Json(json!({"text":r["text"],"pending":r["pending"]})).into_response();
    }
    if ["repoUrl", "prompt"]
        .iter()
        .any(|k| v[k].as_str().is_none_or(str::is_empty))
        || ["baseRef", "mode", "cli", "model"]
            .iter()
            .any(|k| v.get(k).is_some_and(|x| !x.is_string()))
    {
        return err(400, "Invalid request body");
    }
    let field = |k: &str| v[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    let mut body = json!({"repo":{"url":v["repoUrl"],"base_ref":field("baseRef").unwrap_or("main")},"spec":{"prompt":v["prompt"]},"mode":field("mode").unwrap_or("solo")});
    for k in ["cli", "model"] {
        if let Some(s) = field(k) {
            body["requirements"][k] = json!(s)
        }
    }
    let (n, r) = send("/v1/tasks", Some(body)).await;
    if let Some(id) = r["id"].as_str() {
        return (StatusCode::CREATED, Json(json!({"task_id":id}))).into_response();
    }
    let n = if (400..600).contains(&n) { n } else { 503 };
    err(
        n,
        &format!("Conductor hub refused the task creation (HTTP {n})"),
    )
}
async fn delegate(
    State(app): State<App>,
    h: HeaderMap,
    policy: Option<axum::Extension<keys::Policy>>,
    b: Bytes,
) -> Response {
    let err = |n, msg: &str| {
        (
            StatusCode::from_u16(n).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"error":msg})),
        )
            .into_response()
    };
    let master = app.key.as_ref().is_some_and(|s| {
        h.get(header::AUTHORIZATION).and_then(|s| s.to_str().ok())
            == Some(format!("Bearer {s}").as_str())
    });
    if !master && !auth::valid(&app, &h) && policy.is_none() {
        return err(401, "Unauthorized: missing or invalid API key");
    }
    let enabled = app.store.run(|db| getv(db, "settings", "a2aEnabled")).await;
    match enabled {
        Ok(Value::Bool(true)) => {}
        Err(e) => return internal(e),
        _ => {
            return err(
                503,
                "A2A endpoint is disabled. Enable it from the Endpoints page.",
            );
        }
    }
    let Ok(v) = serde_json::from_slice::<Value>(&b) else {
        return err(400, "Invalid JSON body");
    };
    let invalid = || {
        err(
            400,
            "Invalid A2A task: provide messages[] (and metadata.conductor)",
        )
    };
    let Some(ms) = v["messages"].as_array().filter(|a| {
        !a.is_empty()
            && a.iter()
                .all(|m| m["content"].is_string() && m["role"].is_string())
    }) else {
        return invalid();
    };
    let skill = v["skill"].as_str().unwrap_or("conductor");
    let c = &v["metadata"]["conductor"];
    let repo = &c["repo"];
    if skill != "conductor" && !skill.starts_with("conductor-cli-") {
        return err(
            400,
            "Only Conductor fleet skills are delegable here (conductor / conductor-cli-<profile>)",
        );
    }
    if repo["url"].as_str().is_none_or(str::is_empty) {
        return err(
            400,
            "Delegation requires metadata.conductor.repo.url (the fleet works on git repos)",
        );
    }
    let prompt = &ms
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .unwrap_or_else(|| ms.last().unwrap())["content"];
    let mut body = json!({"repo":{"url":repo["url"],"base_ref":repo["base_ref"].as_str().unwrap_or("main")},"spec":{"prompt":prompt},"mode":c["mode"].as_str().unwrap_or("solo")});
    if let Some(cli) = skill
        .strip_prefix("conductor-cli-")
        .or_else(|| c["cli"].as_str())
    {
        body["requirements"]["cli"] = cli.into()
    }
    if c["model"].is_string() {
        body["requirements"]["model"] = c["model"].clone()
    }
    let (n, r) = send("/v1/tasks", Some(body)).await;
    if let Some(id) = r["id"].as_str().filter(|_| (200..300).contains(&n)) {
        return(StatusCode::CREATED,Json(json!({"conductor_task_id":id,"state":"submitted","note":"States flow back through the SSE→A2A mirror (GET /api/a2a/tasks, skill=conductor)."}))).into_response();
    }
    let n = if (400..600).contains(&n) { n } else { 503 };
    err(
        n,
        &format!("Conductor hub refused the delegation (HTTP {n})"),
    )
}
