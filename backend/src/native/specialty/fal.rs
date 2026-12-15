//! The gateway only sends credentials to fixed Fal origins. Tracking URLs from
//! receipts are revalidated on each read, including jobs written by TypeScript.
use super::*;
use axum::extract::Path;
use chrono::Utc;
mod artifacts;

mod socket;
pub(crate) use socket::FalSockets;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/providers/{id}/fal",
            get(handle).put(handle).delete(handle),
        )
        .route("/v1/fal/models", get(handle))
        .route("/v1/fal/run", post(handle))
        .route("/v1/fal/jobs/{id}", get(handle).delete(handle).post(handle))
        .route("/api/v1/fal/models", get(handle))
        .route("/api/v1/fal/run", post(handle))
        .route(
            "/api/v1/fal/jobs/{id}",
            get(handle).delete(handle).post(handle),
        )
}
fn endpoint(value: &str) -> Option<String> {
    let id = match value {
        "flux-2-max"
        | "flux-2-pro"
        | "flux-2-flex"
        | "flux-pro/v1.1"
        | "flux-pro/v1.1-ultra"
        | "flux/dev"
        | "flux/schnell"
        | "ideogram/v3"
        | "bria/text-to-image/3.2"
        | "bytedance/seedream/v4.5/text-to-image"
        | "bytedance/dreamina/v3.1/text-to-image"
        | "recraft/v4/pro/text-to-image"
        | "recraft/v4/text-to-image"
        | "stable-diffusion-v35-medium"
        | "nano-banana-pro"
        | "nano-banana-2"
        | "veo3.1/lite"
        | "ace-step" => format!("fal-ai/{value}"),
        _ => value.to_string(),
    };
    (id.len() <= 300
        && regex::Regex::new(r"^[a-zA-Z0-9_-]+(/[a-zA-Z0-9_.-]+)+$")
            .unwrap()
            .is_match(&id)
        && !id.split('/').any(|s| matches!(s, "." | "..")))
    .then_some(id)
}
fn resolve<'a>(spec: &'a Value, v: &'a Value) -> Option<&'a Value> {
    let mut schema = v;
    for _ in 0..16 {
        let Some(reference) = schema["$ref"].as_str() else {
            return Some(schema);
        };
        schema = spec.pointer(reference.strip_prefix('#')?)?;
    }
    None
}
fn compile(d: &Value) -> Option<(Value, jsonschema::Validator)> {
    let spec = &d["openapi"];
    if !string(&spec["openapi"]).starts_with("3.") {
        return None;
    }
    let paths = spec["paths"].as_object()?;
    let posts = paths
        .iter()
        .filter(|(k, v)| {
            v["post"].is_object() && !k.contains("{request_id}") && !k.ends_with("/stream")
        })
        .collect::<Vec<_>>();
    let post = if posts.len() == 1 {
        posts[0].1
    } else {
        posts
            .iter()
            .find(|(k, _)| k.trim_start_matches('/') == string(&d["endpoint_id"]))?
            .1
    };
    let body = resolve(spec, &post["post"]["requestBody"])?;
    let mut schema = resolve(spec, &body["content"]["application/json"]["schema"])?.clone();
    if schema.as_object()?.is_empty() {
        return None;
    }
    let mut caps = json!({"category":d["metadata"]["category"],"kind":d["metadata"]["kind"].as_str().unwrap_or("inference"),"inputs":schema.get("properties").cloned().unwrap_or(json!({})),"required":arr(&schema["required"]),"transports":{"direct":true,"queue":paths.keys().any(|k|k.contains("{request_id}/status")),"stream":false,"realtime":false,"http-websocket":true},"transport_inputs":{},"reasoning":{},"verification":"schema-validated"});
    if let Some((_, schema, _)) = socket::realtime(d) {
        caps["transports"]["realtime"] = json!(true);
        caps["transport_inputs"]["realtime"] = json!({"inputs":schema.get("properties").cloned().unwrap_or(json!({})),"required":arr(&schema["required"])});
    }
    schema["components"] = spec["components"].clone();
    Some((caps, jsonschema::validator_for(&schema).ok()?))
}
async fn load(app: &App, ns: &'static str, k: &str) -> Result<Value> {
    let k = k.to_owned();
    app.store.run(move |db| panel::getv(db, ns, &k)).await
}
async fn save(app: &App, ns: &'static str, key: &str, v: &Value) -> Result<()> {
    let k = key.to_owned();
    let v = v.clone();
    app.store.run(move |db| panel::put(db, ns, &k, &v)).await
}
fn normalize(v: Value) -> Value {
    fn visit(v: &Value, path: String, out: &mut Vec<Value>) {
        let link =
            |s: &str| s.starts_with("https://") || s.starts_with("data:") || s.starts_with("blob:");
        if link(string(v)) {
            out.push(json!({"url":v,"path":path}));
            return;
        }
        if let Some(o) = v.as_object() {
            if link(string(&v["url"])) {
                let mut item = v.clone();
                item["path"] = path.clone().into();
                out.push(item)
            }
            for (k, f) in o {
                if k != "url" {
                    visit(f, format!("{path}.{k}"), out)
                }
            }
        }
        for (i, f) in arr(v).iter().enumerate() {
            visit(f, format!("{path}[{i}]"), out)
        }
    }
    let mut artifacts = vec![];
    visit(&v, "$".into(), &mut artifacts);
    json!({"output":v,"artifacts":artifacts})
}
struct Session {
    client: reqwest::Client,
    fixture: Fixture,
    account: audio::Account,
}
impl Session {
    fn req(&self, m: Method, base: &str) -> reqwest::RequestBuilder {
        self.client.request(m, url(base, &self.fixture)).header(
            header::AUTHORIZATION,
            format!("Key {}", self.account.secret),
        )
    }
    async fn discover(&self, q: &QueryMap) -> Result<Value> {
        let keys = [
            "q",
            "category",
            "cursor",
            "limit",
            "endpoint_id",
            "expand",
            "status",
        ];
        let query = q
            .iter()
            .filter(|(k, _)| keys.contains(&k.as_str()))
            .collect::<Vec<_>>();
        let (status, v) = fetch(
            self.req(Method::GET, "https://api.fal.ai/v1/models")
                .query(&query),
        )
        .await?;
        anyhow::ensure!(
            status.is_success() && v["models"].is_array(),
            "Discovery failed"
        );
        Ok(v)
    }
}
fn tracking(link: &str, request: &str) -> bool {
    !request.is_empty()
        && request
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        && link.starts_with("https://queue.fal.run/")
        && reqwest::Url::parse(link).is_ok_and(|u| {
            u.host_str() == Some("queue.fal.run") && u.path().split('/').any(|p| p == request)
        })
}
async fn track(
    app: &App,
    s: Session,
    mut job: Value,
    cancel: bool,
    result: bool,
) -> Result<Response> {
    let id = string(&job["id"]).to_string();
    let request = string(&job["requestId"]).to_string();
    if job["status"] == "CANCELLED" {
        return Ok(Json(json!({"id":id,"status":job["status"]})).into_response());
    }
    let uri = string(&job[if cancel { "cancelUrl" } else { "statusUrl" }]);
    if !tracking(uri, &request) {
        return Ok(plain(409, "Fal tracking URL unavailable"));
    }
    let (code, v) = fetch(s.req(if cancel { Method::PUT } else { Method::GET }, uri)).await?;
    if !code.is_success() {
        return Ok(plain(502, "Fal tracking failed"));
    }
    let status = if cancel {
        if v["status"] == "OK" {
            "CANCELLED"
        } else {
            "CANCELLATION_REQUESTED"
        }
    } else if nonempty(&v["status"]) {
        string(&v["status"])
    } else {
        return Ok(plain(502, "Invalid fal job status"));
    };
    job["status"] = status.into();
    save(app, "falJobs", &id, &job).await?;
    let payload = if cancel {
        json!({"id":id,"status":status})
    } else if status == "COMPLETED" && result {
        let uri = string(&job["responseUrl"]);
        if !tracking(uri, &request) {
            return Ok(plain(502, "Invalid fal result URL"));
        }
        let (status_code, v) = fetch(s.req(Method::GET, uri)).await?;
        if !status_code.is_success() {
            return Ok(plain(502, "Fal result failed"));
        }
        let mut out = normalize(v);
        out["id"] = id.clone().into();
        out["status"] = status.into();
        out
    } else {
        json!({"id":id,"request_id":request,"status":status,"queue_position":v["queue_position"],"metrics":v["metrics"]})
    };
    Ok((code, [("x-request-id", id)], Json(payload)).into_response())
}

async fn handle(
    State(app): State<App>,
    Path(p): Path<QueryMap>,
    Query(q): Query<QueryMap>,
    req: Request,
) -> Response {
    match run(app, p, q, req).await {
        Ok(r) => r,
        Err(_) => plain(502, "Fal request failed"),
    }
}
async fn run(app: App, p: QueryMap, q: QueryMap, req: Request) -> Result<Response> {
    let start = Instant::now();
    let (head, body) = req.into_parts();
    let admin = head.uri.path().starts_with("/api/providers/");
    if admin && !auth::valid(&app, &head.headers) {
        return Ok(management::denied(StatusCode::UNAUTHORIZED, "Unauthorized"));
    }
    if !app
        .store
        .run(|db| flags::disabled_by_default(db, "FAL_NATIVE_ENABLED"))
        .await?
    {
        return Ok(plain(404, "Fal native gateway is disabled"));
    }
    let policy = head
        .extensions
        .get::<keys::Policy>()
        .cloned()
        .map(axum::Extension);
    let fixture = head
        .extensions
        .get::<AudioFixturePort>()
        .copied()
        .map(axum::Extension);
    if !admin
        && policy.is_none()
        && !auth::valid(&app, &head.headers)
        && head.extensions.get::<mcp::Caller>().is_none()
    {
        return Ok(plain(401, "Authentication required"));
    }
    let owner = policy
        .as_ref()
        .map(|x| x.id.clone())
        .unwrap_or_else(|| "dashboard".into());
    let method = head.method;
    let execute = method == Method::POST;
    let tracking_job = head.uri.path().contains("/jobs/");
    let id = p.get("id").cloned().unwrap_or_default();
    let job = if tracking_job {
        load(&app, "falJobs", &id).await?
    } else {
        Value::Null
    };
    let socket_job = matches!(
        job["transport"].as_str(),
        Some("realtime" | "http-websocket")
    );
    if tracking_job && execute && !socket_job {
        return Ok(plain(404, "Fal WebSocket job not found"));
    }
    if tracking_job && (job["owner"] != owner || job["id"] != id) {
        return Ok(plain(404, "Fal job not found"));
    }
    let mut input = if execute || method == Method::PUT {
        let Ok(bytes) = to_bytes(body, 16 * 1024 * 1024).await else {
            return Ok(plain(413, "Body too large"));
        };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
            return Ok(plain(400, "Invalid request"));
        };
        v
    } else {
        Value::Null
    };
    let pin = if admin {
        Some(id)
    } else if tracking_job {
        job["connectionId"].as_str().map(str::to_owned)
    } else if execute {
        input["connection_id"].as_str().map(str::to_owned)
    } else {
        q.get("connection_id").cloned()
    };
    let raw = if tracking_job {
        Some(string(&job["endpoint"]))
    } else if method == Method::GET {
        q.get("endpoint_id").map(String::as_str)
    } else if method == Method::DELETE {
        Some(q.get("endpoint_id").map_or("", String::as_str))
    } else {
        Some(string(&input["endpoint_id"]))
    };
    let ep = raw.and_then(endpoint);
    if raw.is_some() && ep.is_none() {
        return Ok(plain(
            400,
            "A fal endpoint must be an owner/app[/subpath] ID",
        ));
    }
    let model = format!("fal-ai/{}", ep.as_deref().unwrap_or("*"));
    let account = match credentials(&app, &policy, "fal-ai", &model, pin).await {
        Ok(a) => a,
        Err(_) if admin => return Ok(plain(404, "Fal connection not found")),
        Err(r) => return Ok(r),
    };
    if tracking_job
        && method == Method::GET
        && let Some(artifact) = q.get("artifact").filter(|s| !s.is_empty())
    {
        return Ok(app
            .server
            .as_ref()
            .unwrap()
            .fal
            .files
            .lock()
            .await
            .get(string(&job["id"]), artifact));
    }
    let session = Session {
        client: client()?,
        fixture,
        account,
    };
    if socket_job {
        let res = socket::action(&app, job, method, &input).await?;
        if execute && res.status().is_success() {
            record(
                &app,
                policy,
                session.account,
                model,
                "fal-ai",
                StatusCode::OK,
                start,
            )
            .await?;
        }
        return Ok(res);
    }
    if tracking_job {
        return track(
            &app,
            session,
            job,
            method == Method::DELETE,
            q.get("result").is_some_and(|v| v == "true"),
        )
        .await;
    }
    let Some(ep) = ep else {
        return Ok(Json(session.discover(&q).await?).into_response());
    };
    let cache_key = format!("{}:{ep}", session.account.id);
    let ns = "falDefinitions";
    if method == Method::DELETE {
        save(&app, ns, &cache_key, &Value::Null).await?;
        return Ok(Json(json!({"endpoint_id":ep,"deleted":true})).into_response());
    }
    let manual = method == Method::PUT;
    let now = Utc::now().timestamp_millis();
    let cached = load(&app, ns, &cache_key).await?;
    let hit = !cached.is_null()
        && (cached["manual"] == true
            || (!q.get("refresh").is_some_and(|x| x == "true")
                && cached["at"].as_i64().unwrap_or_default() > now - 3600000));
    let mut definition = if manual {
        if input.as_object().is_none_or(|obj| {
            obj.keys()
                .any(|k| !matches!(k.as_str(), "endpoint_id" | "metadata" | "openapi"))
        }) || input.get("metadata").is_some_and(|v| !v.is_object())
        {
            return Ok(plain(400, "Invalid registration"));
        }
        input["endpoint_id"] = ep.clone().into();
        input.clone()
    } else if hit {
        cached["definition"].clone()
    } else {
        let page = session
            .discover(&QueryMap::from([
                ("endpoint_id".into(), ep.clone()),
                ("expand".into(), "openapi-3.0".into()),
            ]))
            .await?;
        let Some(model) = arr(&page["models"]).iter().find(|m| m["endpoint_id"] == ep) else {
            return Ok(plain(
                404,
                "Fal endpoint was not discovered; register a schema override",
            ));
        };
        model.clone()
    };
    let Some((caps, validator)) = compile(&definition) else {
        return Ok(plain(400, "Missing fal JSON input schema"));
    };
    if manual || !hit {
        save(
            &app,
            ns,
            &cache_key,
            &json!({"definition":definition,"manual":manual,"at":now}),
        )
        .await?
    }
    if manual {
        return Ok(Json(json!({"endpoint_id":ep,"capabilities":caps,"verification":"schema-validated","execution_path":"/v1/fal/run"})).into_response());
    }
    if !execute {
        definition["capabilities"] = caps;
        return Ok(Json(definition).into_response());
    }
    let mode = input["transport"].as_str().unwrap_or("queue");
    if !matches!(mode, "queue" | "direct" | "realtime" | "http-websocket")
        || caps["transports"][mode] != true
    {
        return Ok(plain(400, "Unsupported fal transport"));
    }
    let (path, validator) = if mode == "realtime" {
        let Some((path, _, validator)) = socket::realtime(&definition) else {
            return Ok(plain(400, "Invalid fal realtime schema"));
        };
        (path, validator)
    } else {
        (ep.clone(), validator)
    };
    if !input["input"].is_object()
        || !validator.is_valid(&input["input"])
        || relay::guard::detections(&json!({"prompt":input["input"].to_string()})).is_some()
    {
        return Ok(plain(400, "Invalid fal input"));
    }
    if head.headers.contains_key("idempotency-key") {
        return Ok(plain(400, "Idempotency-Key unavailable for this transport"));
    }
    if matches!(mode, "realtime" | "http-websocket") {
        let job = json!({"id":uuid::Uuid::new_v4().to_string(),"owner":owner,"endpoint":ep,"connectionId":session.account.id,"createdAt":now,"kind":caps["kind"],"transport":mode,"status":if mode=="realtime"{"REALTIME"}else{"HTTP_WEBSOCKET"}});
        let response = socket::open(&app, &session, job, &path, validator, &input["input"]).await?;
        if response.status().is_success() {
            record(
                &app,
                policy,
                session.account,
                model,
                "fal-ai",
                StatusCode::OK,
                start,
            )
            .await?;
        }
        return Ok(response);
    }
    let origin = if mode == "queue" {
        "queue.fal.run"
    } else {
        "fal.run"
    };
    let (status, payload) = fetch(
        session
            .req(Method::POST, &format!("https://{origin}/{ep}"))
            .json(&input["input"]),
    )
    .await?;
    if !status.is_success() {
        return Ok(plain(status.as_u16(), "Fal execution failed"));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let kind = &caps["kind"];
    let mut job = json!({"id":id,"owner":owner,"endpoint":ep,"connectionId":session.account.id,"createdAt":now,"kind":kind,"transport":mode,"status":"COMPLETED"});
    let (code, reply) = if mode == "queue" {
        let request = string(&payload["request_id"]);
        for (k, name) in [
            ("response_url", "responseUrl"),
            ("status_url", "statusUrl"),
            ("cancel_url", "cancelUrl"),
        ] {
            if k == "cancel_url" && payload[k].is_null() {
                continue;
            }
            if !tracking(string(&payload[k]), request) {
                return Ok(plain(502, "Invalid fal tracking URL"));
            }
            job[name] = payload[k].clone();
        }
        job["status"] = "IN_QUEUE".into();
        job["requestId"] = request.into();
        let path = format!("/v1/fal/jobs/{id}");
        (
            StatusCode::ACCEPTED,
            json!({"id":id,"request_id":request,"status":"IN_QUEUE","kind":kind,"status_url":path,"response_url":format!("{path}?result=true"),"cancel_url":job.get("cancelUrl").map(|_|&path)}),
        )
    } else {
        (StatusCode::OK, normalize(payload))
    };
    save(&app, "falJobs", &id, &job).await?;
    record(&app, policy, session.account, model, "fal-ai", code, start).await?;
    Ok((code, [("x-request-id", id)], Json(reply)).into_response())
}
