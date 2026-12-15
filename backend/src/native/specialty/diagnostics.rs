//! Admin diagnostics run through the native chat router. Pins live in request
//! extensions and can never be supplied by public HTTP clients.
use super::*;
use axum::{body::Body, extract::Path};
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/models/test", post(handle))
        .route("/api/models/test-all", post(handle))
        .route("/api/models/probe", post(handle))
        .route("/api/providers/{id}/test-message", post(handle))
        .route("/api/providers/sync-models", post(handle))
        .route("/api/assess", get(handle).post(handle))
        .route("/api/playground/improve-prompt", post(handle))
}
async fn handle(
    State(app): State<App>,
    Path(p): Path<QueryMap>,
    Query(q): Query<QueryMap>,
    req: Request,
) -> Response {
    if !auth::valid(&app, req.headers()) {
        return management::denied(StatusCode::UNAUTHORIZED, "Authentication required");
    }
    let (head, body) = req.into_parts();
    let Ok(bytes) = to_bytes(body, 1024 * 1024).await else {
        return plain(413, "Request too large");
    };
    let v = if bytes.is_empty() {
        json!({})
    } else if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
        v
    } else {
        return plain(400, "Invalid JSON body");
    };
    let suffix = head.uri.path().rsplit('/').next().unwrap_or_default();
    let result = match suffix {
        "sync-models" => sync(app, v).await,
        "assess" => assess(app, v, q, head.method).await,
        "improve-prompt" => improve(app, v).await,
        "probe" => probe(app, v).await,
        _ => test(app, v, p, suffix).await,
    };
    result.unwrap_or_else(internal)
}
async fn sync(app: App, v: Value) -> Result<Response> {
    let names = arr(&v["providers"]);
    if names.is_empty() || !names.iter().all(nonempty) {
        return Ok(plain(400, "Select at least one provider to sync"));
    }
    let active=app.store.run(|db|rows(db,"SELECT id,provider FROM provider_connections WHERE is_active=1 ORDER BY priority,id",[])).await?;
    let mut results = vec![];
    let mut seen = std::collections::HashSet::new();
    for name in names.iter().map(string) {
        if !seen.insert(name) {
            continue;
        }
        let mut synced = 0;
        let mut failed = 0;
        for a in active.iter().filter(|a| a["provider"] == name) {
            let id = string(&a["id"]);
            if !config::valid_name(id) {
                failed += 1;
                continue;
            }
            let uri = format!("/api/providers/{id}/sync-models").parse()?;
            let r = providers::probe(State(app.clone()), uri, Default::default()).await;
            if r.status().is_success() {
                synced += 1
            } else {
                failed += 1
            }
        }
        results.push(json!({"provider":name,"synced":synced,"failed":failed}))
    }
    Ok(Json(json!({"results":results})).into_response())
}
pub(super) async fn chat(app: &App, body: Value, pin: Option<&str>) -> Result<(StatusCode, Value)> {
    let mut req = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("x-client-name", "dashboard-test")
        .body(Body::from(body.to_string()))?;
    if let Some(id) = pin {
        req.extensions_mut()
            .insert(proxy::TestConnection(id.into()));
    }
    let res = proxy::forward(State(app.clone()), req).await;
    let code = res.status();
    let bytes = to_bytes(res.into_body(), 2 * 1024 * 1024).await?;
    Ok((code, serde_json::from_slice(&bytes).unwrap_or_default()))
}
fn msg(code: u16, s: &str) -> Response {
    (
        StatusCode::from_u16(code).unwrap(),
        Json(json!({"error":{"message":s}})),
    )
        .into_response()
}
async fn attempt(
    app: &App,
    model: &str,
    pin: Option<&str>,
    prompt: &str,
) -> Result<(StatusCode, Value)> {
    let start = Instant::now();
    let body = json!({"model":model,"messages":[{"role":"user","content":prompt}],"max_tokens":64,"stream":false});
    let (code, v) = chat(app, body, pin).await?;
    let elapsed = start.elapsed().as_millis();
    let answer = string(&v["choices"][0]["message"]["content"]);
    if code.is_success() && !answer.is_empty() {
        return Ok((
            code,
            json!({"status":"ok","responseText":answer,"latencyMs":elapsed}),
        ));
    }
    let code = if code.is_success() {
        StatusCode::BAD_GATEWAY
    } else {
        code
    };
    let mut error = json!({"status":"error","latencyMs":elapsed,"error":v["error"]["message"].as_str().unwrap_or("Model test failed"),"statusCode":code.as_u16()});
    if code == StatusCode::TOO_MANY_REQUESTS {
        error["rateLimited"] = true.into()
    }
    Ok((code, error))
}
async fn accounts(app: &App) -> Result<Vec<Value>> {
    app.store.run(|db|rows(db,"SELECT id,provider,is_active,json_extract(CASE WHEN json_valid(provider_specific_data) THEN provider_specific_data ELSE '{}' END,'$.connectionTestModel') test_model FROM provider_connections ORDER BY priority,id",[])).await
}
fn active(v: &Value) -> bool {
    v["isActive"] == true || v["isActive"] == 1
}
async fn test(app: App, v: Value, p: QueryMap, suffix: &str) -> Result<Response> {
    let batch = suffix == "test-all";
    let message = suffix == "test-message";
    let accounts = accounts(&app).await?;
    let pin = p
        .get("id")
        .map(String::as_str)
        .or_else(|| v["connectionId"].as_str());
    let record = accounts.iter().find(|a| Some(string(&a["id"])) == pin);
    let mut provider = string(&v["providerId"]);
    let mut model = string(&v["modelId"]);
    if message {
        let Some(a) = record else {
            return Ok(msg(404, "Connection not found"));
        };
        if !active(a) {
            return Ok(msg(
                409,
                "Activate this account before sending a test message",
            ));
        }
        model = string(&a["testModel"]);
        provider = string(&a["provider"]);
        if model.is_empty() {
            return Ok(msg(400, "Choose a test model for this account first"));
        }
    }
    let ids = if batch {
        arr(&v["modelIds"]).iter().map(string).collect::<Vec<_>>()
    } else {
        vec![model]
    };
    if provider.is_empty() || !(1..=100).contains(&ids.len()) || ids.iter().any(|s| s.is_empty()) {
        let mut details = json!({"_errors":[]});
        let mut issues = vec![];
        for (key, ty) in [
            ("providerId", "string"),
            (
                if batch { "modelIds" } else { "modelId" },
                if batch { "array" } else { "string" },
            ),
        ] {
            let issue = match v.get(key) {
                None => format!("Invalid input: expected {ty}, received undefined"),
                Some(Value::String(s)) if ty == "string" && !s.is_empty() => continue,
                Some(Value::Array(a)) if ty == "array" && !a.is_empty() && a.len() <= 100 => {
                    continue;
                }
                Some(val) if val.is_string() && ty == "string" => {
                    "Too small: expected string to have >=1 characters".to_string()
                }
                _ => format!("Invalid {ty}"),
            };
            issues.push(format!("{key}: {issue}"));
            details[key] = json!({"_errors":[issue]});
        }
        let error = if batch {
            json!({"error":details})
        } else {
            json!({"status":"error","error":format!("Invalid request: {}",issues.join("; "))})
        };
        return Ok((StatusCode::BAD_REQUEST, Json(error)).into_response());
    }
    if batch
        && accounts.iter().any(|a| a["provider"] == provider)
        && !accounts
            .iter()
            .any(|a| a["provider"] == provider && active(a))
    {
        return Ok(msg(
            409,
            &format!("Provider {provider} has no active connections"),
        ));
    }
    if pin.is_some() && !record.is_some_and(|a| active(a) && a["provider"] == provider) {
        return Ok(msg(404, "Connection not found"));
    }
    let settings = app
        .store
        .run(|db| dashboard::values(db, "settings"))
        .await?;
    let prompt = settings
        .get("connectionTestPrompt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("What is 1 + 1? Reply with only the number.");
    let snap = app.current().await?;
    let alias = snap
        .routes
        .providers
        .iter()
        .find(|p| p.id == provider)
        .map(|p| p.alias.as_str())
        .unwrap_or(provider);
    let mut results = json!({});
    let mut stopped = false;
    for (idx, id) in ids.iter().enumerate() {
        if idx > 0 && v["respectRateLimit"] != false {
            tokio::time::sleep(Duration::from_millis(300)).await
        }
        let bare = id
            .strip_prefix(&format!("{provider}/"))
            .or_else(|| id.strip_prefix(&format!("{alias}/")))
            .unwrap_or(id);
        let name = format!("{alias}/{bare}");
        if settings.get("hidePaidModels") == Some(&Value::Bool(true)) && !name.ends_with(":free") {
            if !batch {
                return Ok((StatusCode::FORBIDDEN,Json(json!({"status":"error","error":"Paid model blocked while hidePaidModels is enabled"}))).into_response());
            }
            results[*id] = json!({"status":"error","skipped":true,"error":"Skipped: paid model with hidePaidModels enabled"});
            continue;
        }
        let (code, result) = attempt(&app, &name, pin, prompt).await?;
        if message {
            if !code.is_success() {
                return Ok(msg(code.as_u16(), string(&result["error"])));
            }
            return Ok(Json(json!({"modelId":id,"prompt":prompt,"responseText":result["responseText"],"latencyMs":result["latencyMs"]})).into_response());
        }
        if !batch {
            return Ok((code, Json(result)).into_response());
        }
        results[*id] = result;
        if code == StatusCode::TOO_MANY_REQUESTS && v["respectRateLimit"] != false {
            stopped = true;
            break;
        }
    }
    let mut out = json!({"results":results});
    if stopped {
        out["stoppedEarly"] = true.into();
        out["stopReason"] = "rate_limit".into()
    }
    Ok(Json(out).into_response())
}

async fn probe(app: App, v: Value) -> Result<Response> {
    let targets = arr(&v["targets"]);
    if !(1..=6).contains(&targets.len())
        || v.get("probeAudio").is_some_and(|t| !t.is_boolean())
        || targets.iter().any(|t| {
            let m = string(&t["model"]);
            let c = string(&t["connectionId"]);
            c.is_empty()
                || c.len() > 200
                || m.len() > 512
                || !m
                    .split_once('/')
                    .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
                || t.as_object().is_none_or(|o| o.len() != 2)
        })
    {
        return Ok(plain(400, "Invalid model capability probe targets"));
    }
    let active_accounts = accounts(&app).await?;
    let mut out = vec![];
    let s = app.current().await?;
    for t in targets {
        let id = string(&t["connectionId"]);
        let model = string(&t["model"]);
        if !active_accounts.iter().any(|a| active(a) && a["id"] == id) {
            continue;
        }
        let (prefix, _) = model.split_once('/').unwrap();
        if !s.routes.providers.iter().any(|p| {
            p.connection.as_deref() == Some(id)
                && (p.id == prefix || p.alias == prefix)
                && !p.id.contains("web")
        }) {
            continue;
        }
        let mut caps = json!({});
        for cap in ["chat", "tools", "vision", "audioInput"] {
            let mut body = json!({"model":model,"messages":[{"role":"user","content":"Reply with OK."}],"max_tokens":32,"stream":false});
            match cap {
                "tools" => {
                    body["tools"] = json!([{"type":"function","function":{"name":"echo","parameters":{"type":"object","properties":{}}}}]);
                    body["tool_choice"] = json!({"type":"function","function":{"name":"echo"}})
                }
                "vision" => {
                    body["messages"][0]["content"] = json!([{"type":"text","text":"Name the pixel color."},{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}}])
                }
                "audioInput" if v["probeAudio"] != true => continue,
                "audioInput" => {
                    body["messages"][0]["content"] = json!([{"type":"text","text":"Describe the audio."},{"type":"input_audio","input_audio":{"format":"wav","data":"UklGRiYAAABXQVZFZm10IBAAAAABAAEAQB8AAIA+AAACABAAZGF0YQIAAAAAAA=="}}])
                }
                _ => {}
            }
            let (code, r) = chat(&app, body, Some(id)).await?;
            let answer = &r["choices"][0]["message"];
            let verdict = match code.as_u16() {
                200..=299
                    if if cap == "tools" {
                        !arr(&answer["tool_calls"]).is_empty()
                    } else {
                        nonempty(&answer["content"])
                    } =>
                {
                    "answered"
                }
                401 | 403 => "auth",
                404 => "not_found",
                429 => "rate_limited",
                408 | 504 => "timeout",
                503 => "unavailable",
                _ => "error",
            };
            caps[cap] = json!({"verdict":verdict,"probedAt":chrono::Utc::now().timestamp_millis()});
            if (cap == "chat" && verdict != "answered")
                || matches!(verdict, "auth" | "rate_limited")
            {
                break;
            }
        }
        let row = json!({"connectionId":id,"model":model,"capabilities":caps});
        out.push(row.clone());
        app.store.run(move|db|{
 let tx=db.unchecked_transaction()?;
 for(k,v)in row["capabilities"].as_object().unwrap(){
 tx.execute("INSERT OR REPLACE INTO model_capability_probes(connection_id,model,capability,verdict,probed_at) VALUES(?,?,?,?,?)",params![string(&row["connectionId"]),string(&row["model"]),k,string(&v["verdict"]),v["probedAt"].as_i64()])?;
 }
 tx.commit()?;Ok(())
 }).await?;
    }
    Ok(Json(json!({"results":out})).into_response())
}
async fn assess(app: App, v: Value, q: QueryMap, method: Method) -> Result<Response> {
    if method == Method::GET {
        return Ok(Json(match q.get("action").map(String::as_str){
 Some("combo-health")=>json!({"combos":[],"message":"Combo health requires DB access"}),
 Some(action@("results"|"working"))=>{
 let records=app.store.run(|db|dashboard::values(db,"modelAssessments")).await?;
 let list=records.values().filter(|a|if action=="working"{a["status"]=="working"}else{
 q.get("status").is_none_or(|s|a["status"]==*s)&&q.get("provider").is_none_or(|p|a["providerId"]==*p)&&q.get("category").is_none_or(|c|arr(&a["categories"]).iter().any(|v|v==c))
 }).collect::<Vec<_>>(); json!({"models":list})},
 _=>json!({"endpoints":{"GET ?action=results":"Get assessment results (filter: status, provider, category)","GET ?action=combo-health":"Get combo health status","GET ?action=working":"Get working models only","POST { scope, trigger }":"Run assessment"}})
 }).into_response());
    }
    let scope = &v["scope"];
    let start = Instant::now();
    let snap = app.current().await?;
    let mut models = visible_models(&snap, None)
        .into_iter()
        .filter(|m| !matches!(string(&m["owned_by"]), "combo" | "auto"))
        .collect::<Vec<_>>();
    match scope["type"].as_str() {
        Some("provider") if nonempty(&scope["providerId"]) => {
            models.retain(|m| m["owned_by"] == scope["providerId"])
        }
        Some("model") if nonempty(&scope["modelId"]) => {
            let name = string(&scope["modelId"]);
            models = vec![json!({"id":name,"owned_by":name.split('/').next()})]
        }
        Some("all") => {}
        None if v.get("scope").is_none() => {}
        _ => return Ok(plain(400, "Invalid assessment scope")),
    }
    let mut counts = [0; 3];
    let run = uuid::Uuid::new_v4().to_string();
    for model in &models {
        let id = string(&model["id"]);
        let (code, r) = attempt(&app, id, None, "Answer only with OK.").await?;
        let (status, index) = if code.is_success() {
            ("working", 0)
        } else if code == StatusCode::TOO_MANY_REQUESTS {
            ("rate_limited", 2)
        } else {
            ("failed", 1)
        };
        counts[index] += 1;
        let mut categories = vec![];
        if index == 0 {
            categories.push("chat");
            if r["latencyMs"].as_u64().unwrap_or_default() < 1500 {
                categories.push("fast")
            }
        }
        let record = json!({"providerId":model["owned_by"],"modelId":model["root"].as_str().unwrap_or(id),"status":status,"categories":categories,"latencyMs":r["latencyMs"],"lastTested":chrono::Utc::now().to_rfc3339(),"runId":run});
        let id = id.to_owned();
        app.store
            .run(move |db| panel::put(db, "modelAssessments", &id, &record))
            .await?;
    }
    Ok(Json(json!({"run_id":run,"status":"completed","models_tested":models.len(),"models_passed":counts[0],"models_failed":counts[1],"models_rate_limited":counts[2],"duration_ms":start.elapsed().as_millis()})).into_response())
}
async fn improve(app: App, v: Value) -> Result<Response> {
    let cors = [
        ("access-control-allow-methods", "POST, OPTIONS"),
        ("access-control-allow-headers", "*"),
    ];
    let err = |n: u16, s: &str| {
        (
            StatusCode::from_u16(n).unwrap(),
            cors,
            Json(relay::error_body(n, s)),
        )
            .into_response()
    };
    if !nonempty(&v["model"]) {
        return Ok(err(
            400,
            "model: Invalid input: expected string, received undefined",
        ));
    }
    let mut parts = vec![];
    for key in ["system", "prompt"] {
        if let Some(s) = v[key].as_str().filter(|s| !s.trim().is_empty()) {
            if s.encode_utf16().count() > 50000 {
                return Ok(err(400, "Prompt too long"));
            }
            parts.push(format!("<<{}>>\n{s}", key.to_ascii_uppercase()));
        }
    }
    if parts.is_empty() {
        return Ok(err(
            400,
            "system: At least one of `system` or `prompt` must be non-empty",
        ));
    }
    let tone = match v["tone"].as_str() {
        Some("detailed") => "Be detailed and explicit in the rewrite.",
        Some("concise") | None => "Be concise and direct.",
        _ => return Ok(err(400, "Invalid tone")),
    };
    let body = json!({"model":v["model"],"messages":[{"role":"system","content":panel::CATALOG["prompt"]},{"role":"user","content":format!("{tone}\n\n{}",parts.join("\n\n"))}],"temperature":0.3,"max_tokens":2048,"stream":false});
    let (code, out) = chat(&app, body, None).await?;
    if !code.is_success() {
        return Ok(err(code.as_u16(), "Improve-prompt failed"));
    }
    let text = string(&out["choices"][0]["message"]["content"]);
    if text.is_empty() {
        return Ok(err(502, "Empty or missing content from upstream"));
    }
    let mut result = json!({"tokensIn":out["usage"]["prompt_tokens"].as_u64().unwrap_or(0),"tokensOut":out["usage"]["completion_tokens"].as_u64().unwrap_or(0)});
    if nonempty(&v["system"]) {
        result["improvedSystem"] = text
            .split_once("<<SYSTEM>>")
            .map(|x| x.1)
            .unwrap_or(text)
            .split("<<PROMPT>>")
            .next()
            .unwrap_or_default()
            .trim()
            .into()
    }
    if nonempty(&v["prompt"]) {
        result["improvedPrompt"] = text
            .split_once("<<PROMPT>>")
            .map(|x| x.1)
            .unwrap_or(text)
            .trim()
            .into()
    }
    Ok((cors, Json(result)).into_response())
}
