use super::*;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/compression/compare/verify", post(verify))
        .route("/api/services/cliproxy/accounts", get(health))
}
async fn verify(State(app): State<App>, h: HeaderMap, Json(v): Json<Value>) -> Response {
    if !auth::valid(&app, &h) {
        return management::denied(StatusCode::UNAUTHORIZED, "Authentication required");
    }
    judge(app, v).await.unwrap_or_else(internal)
}
async fn judge(app: App, v: Value) -> Result<Response> {
    let items = arr(&v["items"]);
    let provider = string(&v["provider"]).to_owned();
    let model = string(&v["judgeModel"]).to_owned();
    let cap = v
        .get("costCapUsd")
        .map_or(0.1, |v| v.as_f64().unwrap_or(0.));
    if !(1..=20).contains(&items.len())
        || provider.is_empty()
        || model.is_empty()
        || cap <= 0.
        || cap > 5.
        || items.iter().any(|item| {
            ["id", "original", "compressed"]
                .iter()
                .any(|k| !item[*k].is_string())
        })
    {
        return Ok(plain(400, "Invalid request"));
    }
    let p = provider.clone();
    let m = model.clone();
    let account = app.store.run(move |db| {
            let row=db.query_row("SELECT c.id,coalesce(n.prefix,c.provider) FROM provider_connections c LEFT JOIN provider_nodes n ON c.provider=n.id WHERE c.provider=? AND c.is_active=1 AND coalesce(nullif(c.api_key,''),nullif(c.access_token,'')) IS NOT NULL ORDER BY c.priority LIMIT 1",[&p],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
            Ok((
                row,
                billing::estimate(db, &p, &m, 1, 0)?,
                billing::estimate(db, &p, &m, 0, 1)?,
            ))
    }).await?;
    let (Some((id, prefix)), input, output) = account else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({"error":format!("No credentials configured for provider \"{provider}\"")})),
        )
            .into_response());
    };
    let mut total = 0.;
    let mut results = vec![];
    for item in items {
        if total >= cap {
            results.push(json!({"id":item["id"],"verdict":null,"usdCost":0,"skippedCapped":true}));
            continue;
        }
        let prompt = format!(
            "Answer A (full context):\n{}\n\nAnswer B (compressed context):\n{}",
            string(&item["original"]),
            string(&item["compressed"])
        );
        let body = json!({"model":format!("{prefix}/{model}"),"stream":false,"messages":[{"role":"system","content":"Compare the two answers for material differences in substance, correctness or key facts. Ignore wording and format. Reply with VERDICT: SAME or VERDICT: MATERIALLY_DIFFERS."},{"role":"user","content":prompt}]});
        let mut verdict = "unparseable";
        let mut cost = 0.;
        if let Ok((s, response)) = diagnostics::chat(&app, body, Some(&id)).await
            && s.is_success()
        {
            let message =
                string(&response["choices"][0]["message"]["content"]).to_ascii_lowercase();
            let words = message
                .split(|c: char| !c.is_ascii_alphabetic())
                .collect::<Vec<_>>();
            if words.contains(&"differs") {
                verdict = "materially-differs"
            } else if words.contains(&"same") {
                verdict = "same"
            }
            let usage = &response["usage"];
            cost = input.unwrap_or_default() * usage["prompt_tokens"].as_f64().unwrap_or_default()
                + output.unwrap_or_default()
                    * usage["completion_tokens"].as_f64().unwrap_or_default();
            total += cost
        }
        results
            .push(json!({"id":item["id"],"verdict":verdict,"usdCost":cost,"skippedCapped":false}))
    }
    Ok(Json(json!({"results":results,"totalUsd":total,"capped":total>=cap})).into_response())
}
async fn health(State(app): State<App>, h: HeaderMap) -> Response {
    if !auth::valid(&app, &h) {
        return management::denied(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    let (state, accounts, version) = accounts(&app)
        .await
        .unwrap_or(("unreachable", vec![], None));
    (
        [("cache-control", "no-store")],
        Json(json!({"state":state,"accounts":accounts,"version":version})),
    )
        .into_response()
}
async fn accounts(app: &App) -> Result<(&'static str, Vec<Value>, Option<String>)> {
    let var = |k: &str| std::env::var(k).unwrap_or_default().trim().to_owned();
    let host = var("CLIPROXYAPI_HOST");
    let mut key = var("CLIPROXYAPI_MANAGEMENT_KEY");
    let mut port = var("CLIPROXYAPI_PORT").parse::<u16>().unwrap_or(8317);
    if host.is_empty() && key.is_empty() {
        let row=app.store.run(|db|Ok(db.query_row("SELECT coalesce(port,8317),coalesce(api_key,'') FROM version_manager WHERE tool='cliproxy' AND status!='not_installed'",[],|r|Ok((r.get::<_,u16>(0)?,r.get::<_,String>(1)?))).optional()?)).await?;
        let Some((p, k)) = row else {
            return Ok(("disabled", vec![], None));
        };
        port = p;
        key = app.shared.as_ref().unwrap().decode(k)?;
    }
    if key.is_empty() {
        return Ok(("missing_key", vec![], None));
    }
    if !matches!(host.as_str(), "" | "localhost" | "127.0.0.1" | "::1") {
        return Ok(("unreachable", vec![], None));
    }
    let host = if host == "::1" { "[::1]" } else { "127.0.0.1" };
    let c = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?;
    let request = |path: &str| {
        c.get(format!("http://{host}:{port}{path}"))
            .bearer_auth(&key)
    };
    let mut r = request("/v0/management/auth-files").send().await?;
    if r.status() == StatusCode::NOT_FOUND {
        r = request("/v8/management/credentials").send().await?
    }
    let version = r
        .headers()
        .get("x-cpa-version")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if !r.status().is_success() {
        return Ok((
            match r.status().as_u16() {
                401 | 403 => "unauthorized",
                404 => "unsupported",
                _ => "unreachable",
            },
            vec![],
            version,
        ));
    }
    let mut b = vec![];
    while let Some(part) = r.chunk().await? {
        anyhow::ensure!(b.len() + part.len() <= 4 * 1024 * 1024, "too large");
        b.extend(part)
    }
    let doc: Value = serde_json::from_slice(&b).unwrap_or_default();
    let Some(files) = doc["files"].as_array() else {
        return Ok(("invalid_response", vec![], version));
    };
    let accounts=files.iter().filter(|v|nonempty(&v["auth_index"])).map(|v|{
 let date=|k:&str|v[k].as_str().filter(|s|chrono::DateTime::parse_from_rfc3339(s).is_ok());
 json!({"authIndex":string(&v["auth_index"]),"provider":string(&v["provider"]),"type":string(&v["type"]),"label":string(&v["label"]),"status":string(&v["status"]),"disabled":v["disabled"]==true,"unavailable":v["unavailable"]==true,"createdAt":date("created_at"),"updatedAt":date("updated_at").or_else(||date("modtime")),"nextRetryAfter":date("next_retry_after"),"success":v["success"].as_u64().unwrap_or_default(),"failed":v["failed"].as_u64().unwrap_or_default(),"recentRequests":[],"modelQuotas":{}})
 }).collect();
    Ok(("ready", accounts, version))
}
