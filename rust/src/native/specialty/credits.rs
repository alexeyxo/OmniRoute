//! Fixed provider endpoints for account usage and reset credits.
use super::*;
use sha2::Digest;
const CLAUDE: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX: &str = "https://chatgpt.com/backend-api/wham/usage";
const LIST: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const CONSUME: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v0/management/auth-files", get(files))
        .route("/api/v0/management/reset-quota", post(reset))
        .route("/api/v0/management/api-call", post(call))
        .route("/api/usage/codex-reset-credit", get(credits).post(credits))
        .route("/api/usage/glm-reset-card", get(credits).post(credits))
}
fn denied() -> Response {
    management::denied(StatusCode::UNAUTHORIZED, "Authentication required")
}
fn issue(n: u16, c: &str, s: &str) -> Response {
    (
        StatusCode::from_u16(n).unwrap(),
        Json(json!({"error":s,"code":c})),
    )
        .into_response()
}
fn missing() -> Response {
    issue(404, "auth_not_found", "Auth entry not found.")
}
fn forbidden() -> Response {
    issue(
        403,
        "api_call_not_allowed",
        "This upstream request is not allowed through the CLIProxyAPI compatibility endpoint.",
    )
}
async fn files(State(app): State<App>, h: HeaderMap) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    app.store.run(|db| {
            let mut files = vec![];
            for p in ["claude", "codex"] {
                for r in rows(
                    db,
                    "SELECT id,email,is_active,provider_specific_data AS meta FROM provider_connections WHERE provider=? AND auth_type='oauth' ORDER BY priority,id LIMIT 1000",
                    [p],
                )? {
                    let mut f = json!({"id":r["id"],"provider":p,"auth_index":r["id"],"disabled":r["isActive"]==0||r["isActive"]==false});
                    if nonempty(&r["email"]) {
                        f["email"] = r["email"].clone()
                    }
                    if p == "codex" {
                        let data: Value = serde_json::from_str(string(&r["meta"])).unwrap_or_default();
                        let mut info = json!({});
                        if nonempty(&data["workspaceId"]) {
                            info["chatgpt_account_id"] = data["workspaceId"].clone()
                        }
                        if let Some(plan) = ["chatgptPlanType", "workspacePlanType"]
                            .iter()
                            .find_map(|k| data[k].as_str())
                        {
                            info["chatgpt_plan_type"] = json!(plan);
                            info["plan_type"] = json!(plan)
                        }
                        f["id_token"] = info;
                    }
                    files.push(f);
                }
            }
            Ok(Json(json!({"files":files})).into_response())
    }).await.unwrap_or_else(internal)
}
async fn reset(State(app): State<App>, h: HeaderMap, Json(v): Json<Value>) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let id = string(&v["auth_index"]).to_string();
    if !(1..=256).contains(&id.len()) {
        return bad("Invalid auth_index");
    }
    app.store.run(move |db| {
            let Some(p)=db.query_row("SELECT provider FROM provider_connections WHERE id=? AND provider IN ('codex','claude') AND auth_type='oauth'",[&id],|r|r.get::<_,String>(0)).optional()?else{return Ok(missing())};
            let result = resilience::cooldowns::clear(db, json!({"provider":p,"connectionIds":[id]}))?;
            Ok(Json(json!({"ok":true,"auth_index":id,"cleared":result["cleared"],"lockouts_cleared":result["lockoutsCleared"],"skipped_terminal":result["skippedTerminal"]})).into_response())
    }).await.unwrap_or_else(internal)
}
struct Account {
    provider: String,
    secret: String,
    data: Value,
}
async fn account(app: &App, id: &str, glm: bool) -> Result<Option<Account>> {
    let id = id.to_owned();
    let secrets = app.shared.clone().unwrap();
    app.store.run(move |db| {
            let Some((p,raw,data))=db.query_row("SELECT provider,CASE WHEN ?2 THEN api_key ELSE access_token END,provider_specific_data FROM provider_connections WHERE id=?1 AND (?2 OR auth_type='oauth')",params![id,glm],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?))).optional()?else{return Ok(None)};
            Ok(Some(Account {
                provider: p,
                secret: raw
                    .map(|s| secrets.decode(s))
                    .transpose()?
                    .unwrap_or_default(),
                data: serde_json::from_str(data.as_deref().unwrap_or("{}")).unwrap_or_default(),
            }))
    }).await
}
impl Account {
    fn request(
        &self,
        c: &reqwest::Client,
        method: Method,
        endpoint: &str,
        fixture: &Fixture,
    ) -> reqwest::RequestBuilder {
        let mut req = c
            .request(method, url(endpoint, fixture))
            .bearer_auth(&self.secret)
            .timeout(Duration::from_secs(15))
            .header("accept", "application/json");
        if self.provider == "codex" && nonempty(&self.data["workspaceId"]) {
            req = req.header("chatgpt-account-id", string(&self.data["workspaceId"]))
        }
        if self.provider == "claude" {
            req = req.header("anthropic-beta", "oauth-2025-04-20")
        }
        req
    }
}
async fn call(
    State(app): State<App>,
    fixture: Fixture,
    h: HeaderMap,
    Json(v): Json<Value>,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let id = string(&v["auth_index"]);
    let endpoint = string(&v["url"]);
    let method = string(&v["method"]);
    let provider = match (method, endpoint) {
        ("GET", CLAUDE) => "claude",
        ("GET", CODEX | LIST) | ("POST", CONSUME) => "codex",
        _ => return forbidden(),
    };
    let a = match account(&app, id, false).await {
        Ok(Some(a)) if matches!(a.provider.as_str(), "codex" | "claude") => a,
        Ok(_) => return missing(),
        Err(e) => return internal(e),
    };
    if a.provider != provider {
        return forbidden();
    }
    if a.secret.is_empty() {
        return issue(
            401,
            "token_missing",
            "The account has no OAuth access token.",
        );
    }
    let Ok(c) = client() else {
        return bad("HTTP client unavailable");
    };
    let mut req = a.request(
        &c,
        if method == "GET" {
            Method::GET
        } else {
            Method::POST
        },
        endpoint,
        &fixture,
    );
    if let Some(obj) = v["header"].as_object() {
        for (k, value) in obj {
            let k = k.to_ascii_lowercase();
            if matches!(k.as_str(), "accept" | "content-type")
                || (provider == "claude" && k == "anthropic-beta")
                || (provider == "codex" && matches!(k.as_str(), "openai-beta" | "originator"))
            {
                if string(value).len() > 512 || string(value).contains(['\r', '\n', '\0']) {
                    return bad("Invalid header value");
                }
                req = req.header(k, string(value))
            }
        }
    }
    if method == "POST" && nonempty(&v["data"]) {
        let s = string(&v["data"]);
        if s.len() > 16384 || serde_json::from_str::<Value>(s).is_err() {
            return issue(400, "invalid_data", "`data` must be a JSON-encoded string.");
        }
        req = req
            .body(s.to_owned())
            .header("content-type", "application/json");
    }
    let Ok(mut response) = req.send().await else {
        return issue(502, "upstream_failed", "Upstream request failed.");
    };
    let mut body = vec![];
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= 4 * 1024 * 1024 => {
                body.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return issue(502, "upstream_failed", "Invalid upstream response."),
        }
    }
    Json(json!({"status_code":response.status().as_u16(),"body":String::from_utf8_lossy(&body)}))
        .into_response()
}
fn err(n: u16, code: &str, message: &str) -> Response {
    (
        StatusCode::from_u16(n).unwrap(),
        Json(json!({"ok":false,"code":code,"error":message})),
    )
        .into_response()
}
fn card(r: &Value, kind: &str) -> Option<Value> {
    if r["available"] == false
        || r["redeemed"] == true
        || r["consumed"] == true
        || matches!(
            string(&r["status"]).to_ascii_lowercase().as_str(),
            "consumed" | "redeeming" | "redeemed" | "used" | "expired" | "unavailable"
        )
    {
        return None;
    }
    let id = [
        "recordId",
        "credit_id",
        "creditId",
        "id",
        "packageResetId",
        "resetId",
    ]
    .iter()
    .find_map(|k| {
        r[k].as_str()
            .map(str::to_owned)
            .or_else(|| r[k].as_u64().map(|n| n.to_string()))
    })?;
    if id.is_empty() {
        return None;
    }
    let mut v = json!({"selectionToken":id});
    if !kind.is_empty() {
        v["resetType"] = json!(kind)
    }
    for (src, dst) in [
        ("reset_type", "resetType"),
        ("resetType", "resetType"),
        ("title", "title"),
        ("status", "status"),
        ("description", "description"),
        ("granted_at", "grantedAt"),
        ("expires_at", "expiresAt"),
        ("expireTime", "expiresAt"),
        ("expiresAt", "expiresAt"),
        ("grantType", "grantType"),
    ] {
        if nonempty(&r[src]) {
            v[dst] = r[src].clone()
        }
    }
    if chrono::DateTime::parse_from_rfc3339(string(&v["expiresAt"]))
        .is_ok_and(|t| t <= chrono::Utc::now())
    {
        return None;
    }
    Some(v)
}
fn valid_glm(v: &Value) -> bool {
    v["success"] == true && (v["code"] == 0 || v["code"] == 200)
}
async fn credits(
    State(app): State<App>,
    fixture: Fixture,
    uri: Uri,
    Query(q): Query<QueryMap>,
    m: Method,
    h: HeaderMap,
    b: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let v = serde_json::from_slice::<Value>(&b).unwrap_or_default();
    let glm = uri.path().ends_with("glm-reset-card");
    let id = if m == Method::GET {
        q.get("connectionId").map_or("", |s| s.trim())
    } else {
        string(&v["connectionId"])
    };
    let key = string(&v["idempotencyKey"]);
    let selected = string(&v["creditId"]);
    if m == Method::POST
        && (!(1..=256).contains(&key.len())
            || !(1..=256).contains(&id.len())
            || v.get("creditId").is_some() && !(1..=512).contains(&selected.len()))
    {
        return err(400, "invalid_request_body", "Invalid request body.");
    }
    if !(1..=256).contains(&id.len()) {
        return err(400, "invalid_connection_id", "Invalid connectionId.");
    }
    let a = match account(&app, id, glm).await {
        Ok(Some(a)) => a,
        Ok(None) => return err(404, "connection_not_found", "Connection not found."),
        Err(e) => return internal(e),
    };
    let (list, use_url) = match (glm, a.provider.as_str()) {
        (false, "codex") => (LIST, CONSUME),
        (true, "glm-cn") => (
            "https://open.bigmodel.cn/api/biz/customer-package-reset/list?targetType=PERSONAL",
            "https://open.bigmodel.cn/api/biz/customer-package-reset/use",
        ),
        (true, "glm" | "zai" | "glmt") => (
            "https://api.z.ai/api/biz/customer-package-reset/list?targetType=PERSONAL",
            "https://api.z.ai/api/biz/customer-package-reset/use",
        ),
        _ => {
            return err(
                400,
                "unsupported_reset_credit_provider",
                "Unsupported reset credit provider.",
            );
        }
    };
    if a.secret.is_empty() {
        return err(400, "token_missing", "Missing provider credential.");
    }
    let locks = &app.server.as_ref().unwrap().refresh_locks;
    let slot = sha2::Sha256::digest(id.as_bytes())[0] as usize % locks.len();
    let _lock = locks[slot].lock().await;
    let stamp = keys::secret::fingerprint(&json!([id, key]).to_string());
    let lookup = stamp.clone();
    if m == Method::POST {
        match app
            .store
            .run(move |db| panel::getv(db, "credit_receipt", &lookup))
            .await
        {
            Ok(receipt) if !receipt.is_null() => return Json(receipt).into_response(),
            Err(e) => return internal(e),
            _ => {}
        }
    }
    let upstream = || err(502, "upstream_error", "Reset credit request failed.");
    let Ok(c) = client() else { return upstream() };
    let Ok((status, body)) = fetch(a.request(&c, Method::GET, list, &fixture)).await else {
        return upstream();
    };
    if !status.is_success() {
        return upstream();
    }
    let mut cards = vec![];
    if glm {
        if !valid_glm(&body) {
            return upstream();
        }
        for (k, kind) in [("fiveHourResets", "FIVE_HOUR"), ("weekResets", "WEEK")] {
            let Some(list) = body["data"][k].as_array() else {
                return upstream();
            };
            cards.extend(list.iter().filter_map(|r| card(r, kind)));
        }
    } else {
        let Some(list) = body.as_array().or_else(|| {
            ["credits", "reset_credits", "resetCredits", "items", "data"]
                .iter()
                .find_map(|k| body[k].as_array())
        }) else {
            return upstream();
        };
        cards.extend(list.iter().filter_map(|r| card(r, "")));
    }
    cards.sort_by_key(|v| {
        chrono::DateTime::parse_from_rfc3339(string(&v["expiresAt"]))
            .map_or(i64::MAX, |t| t.timestamp())
    });
    if m == Method::GET {
        let mut payload = json!({"ok":true,"availableCount":cards.len(),"credits":cards});
        if glm {
            for k in ["lastFiveHourResetAt", "lastWeekResetAt"] {
                if let Some(s) = body["data"][k].as_str() {
                    payload[k] = json!(s)
                }
            }
        }
        return Json(payload).into_response();
    }
    let Some(chosen) = cards
        .iter()
        .find(|v| selected.is_empty() || v["selectionToken"] == selected)
    else {
        return err(
            409,
            "no_reset_credit",
            "No matching reset credit is available.",
        );
    };
    let token = string(&chosen["selectionToken"]);
    let data = if glm {
        let mut d = json!({"targetType":"PERSONAL","resetType":chosen["resetType"],"recordId":token.parse::<u64>().map_or_else(|_|json!(token),Value::from),"requestId":key});
        if chosen.get("grantType").is_some() {
            d["grantType"] = chosen["grantType"].clone()
        }
        d
    } else {
        json!({"redeem_request_id":key,"credit_id":token})
    };
    let Ok((status, result)) =
        fetch(a.request(&c, Method::POST, use_url, &fixture).json(&data)).await
    else {
        return upstream();
    };
    if !status.is_success() {
        return upstream();
    }
    let outcome = if glm && valid_glm(&result) {
        "reset"
    } else if !glm {
        let code = ["outcome", "code", "status", "result", "type"]
            .iter()
            .find_map(|k| result[k].as_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
            .replace(['_', '-'], "");
        match code.as_str() {
            "reset" => "reset",
            "alreadyredeemed" => "alreadyRedeemed",
            _ => return upstream(),
        }
    } else {
        return upstream();
    };
    let receipt = json!({"ok":true,"outcome":outcome,"refreshPending":true});
    app.store
        .run(move |db| {
            panel::put(db, "credit_receipt", &stamp, &receipt)?;
            Ok(Json(receipt).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
