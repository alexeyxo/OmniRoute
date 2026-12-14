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
fn glm_usage(v: &Value) -> Option<Value> {
    if !valid_glm(v) {
        return None;
    }
    let data = &v["data"];
    let mut quotas = json!({});
    let mut resettable = false;
    for row in data["limits"].as_array()? {
        let number = |name: &str| {
            row[name]
                .as_f64()
                .or_else(|| row[name].as_str()?.parse().ok())
                .filter(|n| n.is_finite())
        };
        let reset = number("nextResetTime")
            .filter(|n| *n > 0.)
            .and_then(|n| chrono::DateTime::from_timestamp_millis(n as i64))
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        let percent = number("percentage").unwrap_or_default().clamp(0., 100.);
        let kind = string(&row["type"]).to_uppercase();
        if matches!(kind.as_str(), "TOKENS_LIMIT" | "CREDIT_LIMIT") {
            let unit = number("unit").unwrap_or_default() as u64;
            let n = number("number").unwrap_or_default() as u64;
            let weekly = match (unit, n) {
                (3, 5) => false,
                (6, 1) | (4, 7) | (3, 168..) => true,
                _ => !quotas["session"].is_null(),
            };
            let (key, label) = if weekly {
                ("weekly", "Weekly Quota")
            } else {
                ("session", "5 Hours Quota")
            };
            let absolute = number("usage").filter(|n| *n > 0.);
            let used = absolute
                .and_then(|_| number("currentValue"))
                .unwrap_or(percent);
            let remaining = absolute
                .and_then(|_| number("remaining"))
                .unwrap_or(100. - percent);
            let details=arr(&row["models"]).iter().map(|m|json!({"name":string(&m["model"]),"used":m["percentage"].as_f64().unwrap_or_default()})).collect::<Vec<_>>();
            quotas[key] = json!({"used":used,"total":absolute.unwrap_or(100.),"remaining":remaining,"remainingPercentage":100.-percent,"resetAt":reset,"displayName":label,"unlimited":false,"details":details});
            resettable = true;
        } else if kind == "TIME_LIMIT" {
            let total = number("usage")
                .or_else(|| number("total"))
                .unwrap_or_default();
            let remaining = number("remaining").unwrap_or(100. - percent);
            let used = number("currentValue").unwrap_or_else(|| (total - remaining).max(0.));
            let left = if total > 0. {
                (remaining / total * 100.).clamp(0., 100.)
            } else {
                0.
            };
            quotas["mcp_monthly"] = json!({"used":used,"total":total,"remaining":remaining,"remainingPercentage":left,"resetAt":reset,"displayName":"Monthly","unlimited":false});
            if let Some(items) = row["usageDetails"].as_array() {
                quotas["mcp_monthly"]["details"]=json!(items.iter().map(|m|json!({"name":m["modelCode"].as_str().or(m["name"].as_str()).unwrap_or("usage"),"used":m["usage"].as_f64().unwrap_or_default()})).collect::<Vec<_>>());
            }
        }
    }
    let plan = data["planName"]
        .as_str()
        .or(data["level"].as_str())
        .map(|s| {
            s.split_whitespace()
                .filter(|s| !s.eq_ignore_ascii_case("plan"))
                .map(|word| {
                    let mut chars = word.chars();
                    chars.next().unwrap().to_uppercase().to_string()
                        + &chars.as_str().to_lowercase()
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty());
    let mut usage = json!({"quotas":quotas,"plan":plan});
    if !resettable {
        usage["bankedResetCredits"] = json!(0);
    }
    Some(usage)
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
    let selection = keys::secret::fingerprint(selected);
    let lookup = stamp.clone();
    if m == Method::POST {
        match app
            .store
            .run(move |db| panel::getv(db, "credit_receipt", &lookup))
            .await
        {
            Ok(record) if !record.is_null() => {
                if glm && record.get("selection").is_some_and(|v| *v != selection) {
                    return err(
                        409,
                        "idempotency_key_conflict",
                        "This idempotency key is already bound to a different reset-card selection.",
                    );
                }
                return Json(record.get("receipt").cloned().unwrap_or(record)).into_response();
            }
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
                payload[k] = json!(body["data"][k].as_str());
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
    // Persist the successful redemption before the optional usage refresh. A retry
    // after an interrupted refresh must never consume a second credit.
    let mut receipt = json!({"ok":true,"outcome":outcome,"refreshPending":true});
    let pending = json!({"selection":selection,"receipt":receipt});
    let receipt_id = stamp.clone();
    if let Err(e) = app
        .store
        .run(move |db| panel::put(db, "credit_receipt", &receipt_id, &pending))
        .await
    {
        return internal(e);
    }
    let quota_url = if !glm {
        CODEX
    } else if list.starts_with("https://open.bigmodel.cn/") {
        "https://open.bigmodel.cn/api/monitor/usage/quota/limit"
    } else {
        "https://api.z.ai/api/monitor/usage/quota/limit"
    };
    if let Ok((s, usage)) = fetch(a.request(&c, Method::GET, quota_url, &fixture)).await
        && s.is_success()
    {
        let refreshed = if glm {
            let mut parsed = glm_usage(&usage);
            if let Some(data) = &mut parsed
                && data["bankedResetCredits"].is_null()
                && let Ok((status, updated)) =
                    fetch(a.request(&c, Method::GET, list, &fixture)).await
                && status.is_success()
                && valid_glm(&updated)
                && let (Some(short), Some(week)) = (
                    updated["data"]["fiveHourResets"].as_array(),
                    updated["data"]["weekResets"].as_array(),
                )
            {
                data["bankedResetCredits"] = json!(
                    short.iter().filter_map(|r| card(r, "FIVE_HOUR")).count()
                        + week.iter().filter_map(|r| card(r, "WEEK")).count()
                );
            }
            parsed
        } else {
            let converted = crate::bridge::codex_usage(&usage);
            (converted["quotas"] != json!({})).then_some(converted)
        };
        if let Some(usage) = refreshed {
            receipt = json!({"ok":true,"outcome":outcome,"usage":usage});
        }
    }
    app.store
        .run(move |db| {
            panel::put(
                db,
                "credit_receipt",
                &stamp,
                &json!({"selection":selection,"receipt":receipt}),
            )?;
            Ok(Json(receipt).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
