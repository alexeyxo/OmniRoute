//! Model-scoped catalogs, token estimates and specialist inference APIs.
use super::*;
use axum::{
    body::to_bytes,
    extract::Query,
    http::{HeaderMap, Uri},
};
use std::time::{Duration, Instant};
mod chatgpt;
mod checks;
mod collect;
mod credits;
mod cursor_cli;
mod diagnostics;
mod fal;
pub(crate) use chatgpt::SignIns;
pub(crate) use fal::FalSockets;
mod media_ops;
pub(crate) use media_ops::web;
mod metadata;
mod playground;
mod telegram;
pub(crate) mod tokens;
pub(crate) mod wakeups;
type Policy = Option<axum::Extension<keys::Policy>>;
type Fixture = Option<axum::Extension<AudioFixturePort>>;
type QueryMap = BTreeMap<String, String>;
pub(super) fn routes() -> Router<App> {
    let mut r = Router::new()
        .merge(fal::routes())
        .merge(chatgpt::routes())
        .merge(telegram::routes())
        .merge(metadata::routes())
        .merge(cursor_cli::routes())
        .merge(checks::routes())
        .merge(collect::routes())
        .merge(playground::routes())
        .merge(media_ops::routes())
        .merge(credits::routes())
        .merge(wakeups::routes())
        .merge(diagnostics::routes())
        .route("/api/v1/responses/input_tokens", post(tokens::count))
        .route("/api/v1/systemone", get(catalog).post(inference))
        .route("/api/v1/images/upscale", get(upscale))
        .route("/api/v1/media/{id}", get(media))
        .route("/api/v1/explain/routing", get(explain))
        .route("/api/dahl/tokens", post(remote))
        .route("/api/skills/skillssh", get(remote))
        .route("/api/v1/providers/suggested-models", get(remote));
    for p in [
        "systemone/models",
        "muse-code/models",
        "auto-combo/{channel}/candidates",
    ] {
        r = r.route(&format!("/api/v1/{p}"), get(catalog))
    }
    for p in [
        "classify",
        "segment",
        "ocr",
        "web/map",
        "decisions",
        "alpha/search",
    ] {
        r = r.route(&format!("/api/v1/{p}"), post(inference))
    }
    r
}
fn fail(code: u16, message: &str) -> Response {
    (
        StatusCode::from_u16(code).unwrap(),
        CORS,
        Json(relay::error_body(code, message)),
    )
        .into_response()
}
fn arr(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default().trim()
}
fn nonempty(v: &Value) -> bool {
    !string(v).is_empty()
}
fn limit(q: &QueryMap, default: usize, max: usize) -> usize {
    q.get("limit")
        .and_then(|x| x.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(1, max)
}
async fn upscale() -> Response {
    Json(panel::CATALOG["upscale"].clone()).into_response()
}
async fn media(
    State(app): State<App>,
    axum::extract::Path(id): axum::extract::Path<String>,
    policy: Policy,
    h: HeaderMap,
) -> Response {
    let missing = || fail(404, "Media not found");
    let re = regex::Regex::new(r"^([a-f0-9]{16}|none)__[a-f0-9]{32}\.([a-z0-9]{2,5})$").unwrap();
    let Some(parts) = re.captures(&id) else {
        return missing();
    };
    if let Some(p) = policy {
        if keys::secret::fingerprint(&p.id)[..16] != parts[1] {
            return missing();
        }
    } else if &parts[1] != "none" && !auth::valid(&app, &h) {
        return missing();
    }
    let mime = match &parts[2] {
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    };
    let Some(server) = &app.server else {
        return missing();
    };
    let dir = server.data.join("media");
    let path = dir.join(&id);
    if !tokio::fs::symlink_metadata(dir)
        .await
        .is_ok_and(|m| m.is_dir())
        || !tokio::fs::symlink_metadata(&path)
            .await
            .is_ok_and(|m| m.is_file())
    {
        return missing();
    }
    let Ok(file) = tokio::fs::File::open(path).await else {
        return missing();
    };
    let Ok(len) = file.metadata().await.map(|m| m.len()) else {
        return missing();
    };
    (
        CORS,
        [
            (header::CONTENT_TYPE, mime.to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("inline; filename=\"{id}\""),
            ),
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file)),
    )
        .into_response()
}
async fn explain(State(app): State<App>, policy: Policy, Query(q): Query<QueryMap>) -> Response {
    let key = policy.map(|p| p.id.clone());
    let n = limit(&q, 50, 200) as i64;
    let request = q.get("requestId").cloned();
    let events=app.store.run(move|db|rows(db,"SELECT d.request_id,d.created_at,d.task_type,d.provider_selected provider,d.model_selected model,d.score,d.success,d.latency_ms FROM routing_decisions d WHERE (?1 IS NULL OR EXISTS (SELECT 1 FROM call_logs l WHERE l.id=d.request_id AND l.api_key_id=?1)) AND (?2 IS NULL OR d.request_id=?2) ORDER BY d.id DESC LIMIT ?3",params![key,request,n])).await;
    let events = match events {
        Ok(e) => e,
        Err(e) => return internal(e),
    };
    let mut quality = BTreeMap::<String, (usize, usize)>::new();
    for v in &events {
        let e = quality.entry(string(&v["model"]).into()).or_default();
        e.0 += 1;
        if v["success"] == 1 || v["success"] == true {
            e.1 += 1
        }
    }
    let quality = quality
        .into_iter()
        .map(|(model, (count, success))| json!({"model":model,"count":count,"success":success}))
        .collect::<Vec<_>>();
    ([("cache-control","no-store")],Json(json!({"object":"routing_explain","sinks":["memory","quality"],"otelEnabled":false,"events":events,"quality":quality,"otel":null}))).into_response()
}
fn muse(m: &Value) -> Value {
    let id = string(&m["root"]);
    let family = if id.starts_with("muse-") {
        "muse"
    } else {
        ["llama-4", "llama-3.3", "llama-3.2", "llama-3.1"]
            .into_iter()
            .find(|s| id.contains(s))
            .unwrap_or("llama")
    };
    let mut meta =
        json!({"family":family,"name":m["name"].as_str().unwrap_or(id),"modalities":["text"]});
    if m["capabilities"]["vision"] == true {
        meta["modalities"] = json!(["text", "image"])
    }
    if m["context_length"].is_number() {
        meta["limit"] = m["context_length"].clone()
    }
    if !arr(&m["capabilities"]["effort_tiers"]).is_empty() {
        meta["reasoning"] = true.into()
    }
    json!({"id":id,"object":"model","owned_by":"meta","created":m["created"],"metadata":meta})
}
async fn catalog(
    State(app): State<App>,
    policy: Policy,
    uri: Uri,
    Query(q): Query<QueryMap>,
) -> Response {
    let s = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let list = visible_models(&s, policy.as_deref());
    if uri.path().contains("/muse-code/") {
        let data: Vec<_> = list
            .iter()
            .filter(|v| v["owned_by"] == "muse-code")
            .map(muse)
            .collect();
        return (
            [("cache-control", "private, no-store")],
            Json(json!({"object":"list","data":data})),
        )
            .into_response();
    }
    if uri.path().contains("/auto-combo/") {
        let name = uri.path().split('/').nth(4).unwrap_or_default();
        if name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":_-".contains(&b))
        {
            return fail(400, "Invalid auto channel");
        }
        let mode = name.split(':').next().unwrap_or_default();
        let kind = mode
            .strip_prefix("best-")
            .or_else(|| mode.strip_prefix("pro-"))
            .unwrap_or(mode);
        if !matches!(
            kind,
            "auto"
                | "chat"
                | "fast"
                | "coding"
                | "coding-fast"
                | "reasoning"
                | "vision"
                | "cheap"
                | "offline"
                | "smart"
                | "subscription"
                | "thrifty"
                | "free"
                | "chaos"
                | "multimodal"
                | "claude-opus"
                | "claude-haiku"
                | "claude-sonnet"
        ) {
            return fail(404, "Unknown auto channel");
        }
        let channel = if name == "auto" {
            name.to_owned()
        } else {
            format!("auto/{name}")
        };
        let mut data = vec![];
        for v in list {
            let model = string(&v["id"]);
            let provider = string(&v["owned_by"]);
            if provider == "combo" || provider == "auto" || model.starts_with("auto/") {
                continue;
            }
            if kind.starts_with("claude-") && !model.contains(kind) {
                continue;
            }
            if matches!(kind, "vision" | "multimodal") && v["capabilities"]["vision"] != true {
                continue;
            }
            if (kind == "free" || name.ends_with(":free"))
                && !model.ends_with(":free")
                && v["free"] != true
            {
                continue;
            }
            for p in &s.routes.providers {
                let Some(id) = &p.connection else { continue };
                if p.id != provider
                    || policy
                        .as_ref()
                        .is_some_and(|k| !k.connections.is_empty() && !k.connections.contains(id))
                {
                    continue;
                }
                data.push(json!({"provider":provider,"connectionId":id,"model":model,"modelStr":model,"excluded":false}));
            }
        }
        return (CORS, Json(json!({"channel":channel,"candidates":data}))).into_response();
    }
    let mut data = vec![];
    for mut v in list {
        let name = string(&v["root"]);
        let format = if v["owned_by"] == "openai" && name.starts_with("gpt-6-luna") {
            "decisions"
        } else if name.starts_with("jev-")
            || v["api_format"] == "systemone"
            || matches!(string(&v["owned_by"]), "typesafe" | "subq" | "nace")
        {
            "systemone"
        } else {
            continue;
        };
        v["api_format"] = format.into();
        data.push(v)
    }
    if let Some(id) = q.get("after")
        && let Some(i) = data.iter().position(|v| v["id"] == *id)
    {
        data.drain(..=i);
    }
    data.truncate(limit(&q, 1000, 1000));
    (
        [
            ("cache-control", "no-store"),
            ("x-omniroute-catalog-status", "complete"),
        ],
        Json(json!({"object":"list","data":data})),
    )
        .into_response()
}

pub(crate) fn url(base: &str, fixture: &Fixture) -> String {
    fixture
        .as_ref()
        .map(|port| {
            format!(
                "http://127.0.0.1:{}/{}",
                port.0.0,
                base.trim_start_matches("https://")
            )
        })
        .unwrap_or_else(|| crate::endpoint(base).to_string())
}
pub(super) fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()?)
}
pub(super) async fn fetch(req: reqwest::RequestBuilder) -> Result<(StatusCode, Value)> {
    let mut r = req.send().await?;
    let status = r.status();
    let mut bytes = Vec::new();
    while let Some(c) = r.chunk().await? {
        anyhow::ensure!(
            bytes.len() + c.len() <= 16 * 1024 * 1024,
            "Response too large"
        );
        bytes.extend(c)
    }
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, v))
}
async fn remote(
    State(app): State<App>,
    uri: Uri,
    Query(q): Query<QueryMap>,
    h: HeaderMap,
    fixture: Fixture,
) -> Response {
    let dahl = uri.path().ends_with("dahl/tokens");
    let skills = uri.path().ends_with("skillssh");
    if !dahl && !auth::valid(&app, &h) {
        return management::denied(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    let c = match client() {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let key = q.get("sortBy").map(String::as_str).unwrap_or("downloads");
    let req = if dahl {
        c.post(url("https://inference.dahl.global/tokens", &fixture))
            .header(header::CONTENT_TYPE, "application/json")
    } else if skills {
        c.get(url("https://skills.sh/api/search", &fixture))
            .query(&[
                ("q", q.get("q").cloned().unwrap_or_default()),
                ("limit", limit(&q, 20, 100).to_string()),
            ])
    } else {
        if !matches!(key, "likes" | "downloads")
            || q.get("type").is_some_and(|t| t != "image")
            || q.get("limit")
                .is_some_and(|x| !matches!(x.parse::<usize>(), Ok(1..=50)))
        {
            return fail(400, "Invalid query parameters");
        }
        c.get(url("https://huggingface.co/api/models?inference_provider=hf-inference&pipeline_tag=text-to-image&limit=100",&fixture)).timeout(Duration::from_secs(8))
    };
    let Ok((status, v)) = fetch(req).await else {
        return fail(502, "Upstream fetch failed");
    };
    if dahl {
        return (status, Json(v)).into_response();
    }
    if !status.is_success() {
        return fail(502, "Upstream fetch failed");
    }
    if skills {
        let skills=arr(&v["skills"]).iter().take(limit(&q,20,100)).map(|s|json!({"id":s["id"],"skillId":s["skillId"],"name":s["name"],"installs":s["installs"],"source":s["source"]})).collect::<Vec<_>>();
        return Json(json!({"skills":skills})).into_response();
    }
    let mut data=arr(&v).iter().filter(|m|m["id"].is_string()).map(|m|json!({"id":m["id"],"likes":m["likes"].as_u64().unwrap_or(0),"downloads":m["downloads"].as_u64().unwrap_or(0)})).collect::<Vec<_>>();
    data.sort_by_key(|m| std::cmp::Reverse(m[key].as_u64()));
    data.truncate(limit(&q, 20, 50));
    (
        CORS,
        Json(json!({"object":"list","type":"image","pipeline_tag":"text-to-image","data":data})),
    )
        .into_response()
}
fn plain(code: u16, message: &str) -> Response {
    (
        StatusCode::from_u16(code).unwrap(),
        Json(relay::error_body(code, message)),
    )
        .into_response()
}
async fn alpha(app: App, policy: Policy, v: Value, fixture: Fixture) -> Response {
    let plain = |n: u16, s: &str| {
        (
            StatusCode::from_u16(n).unwrap(),
            [
                ("access-control-allow-methods", "POST, OPTIONS"),
                ("access-control-allow-headers", "*"),
            ],
            Json(json!({"error":{"message":s}})),
        )
            .into_response()
    };
    let cmd = &v["commands"];
    for k in ["open", "click", "find", "screenshot"] {
        if !arr(&cmd[k]).is_empty() {
            return plain(
                400,
                &format!("Unsupported operation for /v1/alpha/search: {k}"),
            );
        }
    }
    let queries = arr(&cmd["search_query"]);
    if queries.is_empty() {
        return plain(400, "commands.search_query must contain at least one query");
    }
    if queries.len() > 32 || queries.iter().any(|q| !nonempty(&q["q"])) {
        return plain(400, "Invalid request");
    }
    let n = match string(&v["response_length"]) {
        "short" => 3,
        "long" => 10,
        _ => 5,
    };
    let mut results = vec![];
    let mut used = 0;
    let mut cost = 0.;
    let local = fixture.map(|axum::Extension(AudioFixturePort(port))| {
        let mut registry = search::PROVIDERS.clone();
        for cfg in registry.values_mut() {
            let path = if cfg["id"] == "ollama-search" {
                "/api/web_search"
            } else {
                ""
            };
            cfg["baseUrl"] = format!("http://127.0.0.1:{port}{path}").into()
        }
        registry
    });
    for query in queries {
        let r = search::run(
            app.clone(),
            policy.as_deref().cloned(),
            json!({"query":string(&query["q"]),"max_results":n}),
            local.as_ref().unwrap_or(&search::PROVIDERS),
        )
        .await;
        if !r.status().is_success() {
            return r;
        }
        let Ok(bytes) = to_bytes(r.into_body(), 4 * 1024 * 1024).await else {
            return plain(502, "Search provider error");
        };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
            return plain(502, "Search provider error");
        };
        used += v["usage"]["queries_used"].as_u64().unwrap_or(1);
        cost += v["usage"]["search_cost_usd"].as_f64().unwrap_or(0.);
        for row in arr(&v["results"]) {
            results.push(json!({"title":row["title"],"url":row["url"],"snippet":row["snippet"]}))
        }
    }
    let output = results
        .iter()
        .map(|r| {
            format!(
                "{} — {} — {}",
                string(&r["title"]),
                string(&r["url"]),
                string(&r["snippet"])
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    ([("access-control-allow-methods","POST, OPTIONS"),("access-control-allow-headers","*")],Json(json!({"encrypted_output":null,"output":output,"results":results,"usage":{"queries_used":used,"search_cost_usd":cost}}))).into_response()
}
async fn credentials(
    app: &App,
    policy: &Policy,
    provider: &'static str,
    model: &str,
    pin: Option<String>,
) -> Result<audio::Account, Response> {
    if policy.as_ref().is_some_and(|p| {
        p.provider.as_deref().is_some_and(|s| s != provider)
            || !p.restrictions.visible(false)
            || !p.allows(model)
    }) {
        return Err(plain(403, "Model not allowed"));
    }
    let Some(secrets) = app.shared.clone() else {
        return Err(unsupported());
    };
    let allowed = policy
        .as_ref()
        .map(|p| p.connections.clone())
        .unwrap_or_default();
    match app
        .store
        .run(move |db| audio::account(db, &secrets, provider, &allowed, pin.as_deref()))
        .await
    {
        Ok(Ok(a)) => Ok(a),
        Ok(Err(status)) => Err(plain(
            status.as_u16(),
            &format!("No credentials for provider: {provider}"),
        )),
        Err(e) => Err(internal(e)),
    }
}
async fn record(
    app: &App,
    policy: Policy,
    account: audio::Account,
    model: String,
    provider: &'static str,
    status: StatusCode,
    start: Instant,
) -> Result<()> {
    if policy.as_ref().is_some_and(|p| p.no_log) {
        return Ok(());
    }
    let key = policy.as_ref().map(|p| p.id.clone());
    let name = policy.map(|p| p.name.clone());
    app.store.run(move|db|{db.execute("INSERT INTO usage_history(api_key_id,api_key_name,provider,model,connection_id,tokens_input,tokens_output,status,success,latency_ms,timestamp) VALUES(?,?,?,?,?,0,0,?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now'))",params![key,name,provider,model,account.id,status.as_u16(),status.is_success(),start.elapsed().as_millis() as i64])?;Ok(())}).await
}
fn public_url(s: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(s) else {
        return false;
    };
    matches!(u.scheme(), "http" | "https")
        && u.username().is_empty()
        && u.password().is_none()
        && u.host_str().is_some_and(|h| {
            let h = h.trim_matches(['[', ']']).trim_end_matches('.');
            h.parse().map(favicon::public).unwrap_or_else(|_| {
                h.contains('.')
                    && !h.ends_with(".local")
                    && !h.ends_with(".localhost")
                    && !h.ends_with(".internal")
            })
        })
}
async fn inference(
    State(app): State<App>,
    policy: Policy,
    uri: Uri,
    fixture: Fixture,
    Json(mut v): Json<Value>,
) -> Response {
    let start = Instant::now();
    let invalid = || plain(400, "Invalid request");
    if !v.is_object() || v.get("model").is_some_and(|m| !nonempty(m)) {
        return invalid();
    }
    if relay::guard::detections(&v).is_some() {
        return plain(400, "Request blocked: potential prompt injection detected");
    }
    let route = uri.path().trim_start_matches("/api/v1/");
    let requested = string(&v["model"]).to_owned();
    let (provider, endpoint, default) = match route {
        "alpha/search" => return alpha(app, policy, v, fixture).await,
        "classify"
            if (nonempty(&v["input"]) || !arr(&v["input"]).is_empty())
                && v.get("labels")
                    .is_none_or(|l| !arr(l).is_empty() && arr(l).iter().all(nonempty)) =>
        {
            ("jina-ai", "https://api.jina.ai/v1/classify", "classify")
        }
        "segment"
            if nonempty(&v["content"])
                && ["return_tokens", "return_chunks"]
                    .iter()
                    .all(|k| v.get(k).is_none_or(Value::is_boolean))
                && v.get("max_chunk_length")
                    .is_none_or(|v| v.as_f64().is_some_and(|n| n > 0.)) =>
        {
            ("jina-ai", "https://segment.jina.ai/", "segment")
        }
        "ocr"
            if nonempty(&v["document"])
                || nonempty(&v["document"]["document_url"])
                || nonempty(&v["document"]["image_url"])
                || v["document"]["image_url"].is_object() =>
        {
            (
                "mistral",
                "https://api.mistral.ai/v1/ocr",
                "mistral-ocr-latest",
            )
        }
        "web/map" if v.get("url").is_none() => {
            return plain(
                400,
                "url: Invalid input: expected string, received undefined",
            );
        }
        "web/map" if public_url(string(&v["url"])) => {
            ("firecrawl", "https://api.firecrawl.dev/v2/map", "map")
        }
        "decisions"
            if matches!(requested.as_str(), "openai/gpt-6-luna" | "gpt-6-luna")
                && !v["input"].is_null()
                && !arr(&v["questions"]).is_empty() =>
        {
            (
                "openai",
                "https://api.openai.com/v1/decisions",
                "gpt-6-luna",
            )
        }
        "systemone"
            if (nonempty(&v["state"]) || v["state"].is_object())
                && v["questions"].as_object().is_some_and(|q| !q.is_empty()) =>
        {
            match requested.split_once('/').map(|x| x.0) {
                Some("openrouter") => (
                    "openrouter",
                    "https://openrouter.ai/api/alpha/decisions",
                    "jev-latest",
                ),
                Some("subq") => ("subq", "https://api.subq.ai/v1/systemone", "jev-latest"),
                Some("nace") => ("nace", "https://console.nace.ai/v1/systemone", "jev-latest"),
                Some("typesafe") | None => (
                    "typesafe",
                    "https://api.typesafe.ai/v1/systemone",
                    "jev-latest",
                ),
                _ => return invalid(),
            }
        }
        _ => return invalid(),
    };
    let model = if requested.is_empty() {
        format!("{provider}/{default}")
    } else {
        requested
    };
    if matches!(route, "ocr" | "systemone" | "decisions") {
        v["model"] = model
            .strip_prefix(&format!("{provider}/"))
            .unwrap_or(&model)
            .into()
    }
    let account = match credentials(&app, &policy, provider, &model, None).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let c = match client() {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let Ok((status, out)) = fetch(
        c.post(url(endpoint, &fixture))
            .bearer_auth(&account.secret)
            .json(&v),
    )
    .await
    else {
        return plain(502, "Upstream fetch failed");
    };
    if let Err(e) = record(&app, policy, account, model, provider, status, start).await {
        return internal(e);
    }
    if status.is_success() && route == "decisions" && !out["answers"].is_array() {
        return plain(502, "Invalid decisions response");
    }
    (status, Json(out)).into_response()
}
