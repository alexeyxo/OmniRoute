use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::Query,
    http::Method,
};
use std::time::Instant;
#[derive(Clone)]
pub struct RouteInfo {
    pub call_id: String,
    pub attempt: usize,
    pub provider: String,
    pub model: String,
}
pub(super) async fn read(response: Response) -> Result<Value> {
    ensure!(
        response.status().is_success(),
        "Backend returned {}",
        response.status()
    );
    let body = to_bytes(response.into_body(), 16 * 1024 * 1024).await?;
    Ok(serde_json::from_slice(&body)?)
}
async fn complete(app: &App, model: &str, messages: &Value) -> Result<Value> {
    agent_chat(app, model, messages, None, "omniroute-mcp").await
}
pub(crate) async fn agent_chat(
    app: &App,
    model: &str,
    messages: &Value,
    policy: Option<keys::Policy>,
    client: &str,
) -> Result<Value> {
    let start = Instant::now();
    let mut request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("x-client-name", client)
        .header("x-omniroute-session-id", client)
        .body(Body::from(
            json!({"model":model,"messages":messages,"stream":false}).to_string(),
        ))?;
    if let Some(policy) = policy {
        request.extensions_mut().insert(policy);
    }
    let response = proxy::forward(State(app.clone()), request).await;
    let info = response.extensions().get::<RouteInfo>().cloned();
    let origin = response
        .extensions()
        .get::<crate::cache::CachedProvider>()
        .cloned();
    let cached = origin.is_some() || response.headers().contains_key("x-omniroute-cache");
    let v = read(response).await?;
    let mut route = json!({"combo":null,"cached":cached,"cost":0.0,"fallbacksTriggered":0,"provider":v["provider"],"routingExplanation":if cached{"Cached response"}else{"Primary route"}});
    let mut result = json!({"content":v["choices"][0]["message"]["content"],"model":v["model"].as_str().unwrap_or(model),"tokens":{"prompt":v["usage"]["prompt_tokens"],"completion":v["usage"]["completion_tokens"]}});
    if let Some(origin) = origin {
        route["provider"] = json!(origin.0);
    }
    if let Some(r) = info {
        route["provider"] = json!(r.provider);
        route["requestId"] = json!(r.call_id);
        route["fallbacksTriggered"] = json!(r.attempt);
        if r.attempt > 0 {
            route["routingExplanation"] = json!("Fallback route");
        }
        result["model"] = json!(r.model);
        let row=app.store.run(move|db|Ok(rows(db,"SELECT l.combo_name,e.cost FROM call_logs l JOIN native_route_events e ON l.id=e.call_id WHERE l.id=?",[r.call_id])?.pop())).await?;
        if let Some(row) = row {
            route["cost"] = row["cost"].clone();
            route["combo"] = row["comboName"].clone();
        }
    }
    route["latencyMs"] = json!(start.elapsed().as_millis());
    Ok(json!({"response":result,"routing":route}))
}
async fn test_combo(app: &App, s: &Snapshot, a: &Value) -> Result<Value> {
    let combo = data::combo(s, a["comboId"].as_str().unwrap())?;
    let messages = json!([{"role":"user","content":a["testPrompt"].as_str().unwrap().chars().take(200).collect::<String>()}]);
    let mut results = vec![];
    for entry in &combo.models {
        let model = entry.pair().0;
        let now = Instant::now();
        let mut item = json!({"model":model,"provider":model.split('/').next(),"success":false,"cost":0,"tokenCount":0});
        match complete(app, model, &messages).await {
            Ok(v) => {
                item["success"] = json!(true);
                item["provider"] = v["routing"]["provider"].clone();
                item["cost"] = v["routing"]["cost"].clone();
                let t = &v["response"]["tokens"];
                item["tokenCount"] = json!(
                    t["prompt"]
                        .as_u64()
                        .unwrap_or_default()
                        .saturating_add(t["completion"].as_u64().unwrap_or_default())
                );
            }
            Err(_) => item["error"] = json!("Provider unavailable"),
        }
        item["latencyMs"] = json!(now.elapsed().as_millis());
        results.push(item);
    }
    let success = results
        .iter()
        .filter(|v| v["success"] == true)
        .collect::<Vec<_>>();
    let fastest = success
        .iter()
        .min_by_key(|v| v["latencyMs"].as_u64())
        .map(|v| &v["provider"]);
    let cheapest = success
        .iter()
        .min_by(|a, b| a["cost"].as_f64().partial_cmp(&b["cost"].as_f64()).unwrap())
        .map(|v| &v["provider"]);
    Ok(
        json!({"results":results,"summary":{"totalProviders":results.len(),"successful":success.len(),"fastestProvider":fastest,"cheapestProvider":cheapest}}),
    )
}
pub(super) async fn patch_combo(
    app: &App,
    s: &Snapshot,
    tool: &str,
    args: &Value,
) -> Result<Value> {
    let combo = data::combo(s, args["comboId"].as_str().unwrap())?;
    let id = combo.id.clone();
    let patch = if tool == "switch_combo" {
        json!({"isActive":args["active"]})
    } else {
        let mut patch = json!({"strategy":args["strategy"]});
        if args["strategy"] == "auto" {
            let mut config = combo
                .extra
                .get("config")
                .filter(|c| c.is_object())
                .cloned()
                .unwrap_or(json!({}));
            if !config["auto"].is_object() {
                config["auto"] = json!({});
            }
            config["auto"]["routingStrategy"] =
                json!(args["autoRoutingStrategy"].as_str().unwrap_or("rules"));
            patch["config"] = config;
        }
        patch
    };
    let updated = read(
        app.store
            .run(move |db| dashboard::write_combo(db, &id, &Method::PUT, patch))
            .await?,
    )
    .await?;
    let value = if tool == "switch_combo" {
        json!({"id":combo.id,"name":combo.name,"enabled":updated["isActive"]})
    } else {
        json!({"id":combo.id,"name":combo.name,"strategy":updated["strategy"],"autoRoutingStrategy":if updated["strategy"]=="auto"{&updated["config"]["auto"]["routingStrategy"]}else{&Value::Null}})
    };
    Ok(json!({"success":true,"combo":value}))
}
pub(super) async fn invoke(app: &App, s: Arc<Snapshot>, tool: &str, args: Value) -> Result<Value> {
    let server = app.server.as_ref().unwrap();
    let uptime = server.started.elapsed().as_secs();
    match tool {
        "pick_fastest_model" => speed::pick(app, &s, args).await,
        "x_search" => {
            let mut search_args = args;
            search_args["search_type"] = json!("x");
            read(search::run(app.clone(), None, search_args, &search::PROVIDERS).await).await
        }
        "compression_status"
        | "compression_configure"
        | "list_compression_combos"
        | "compression_combo_stats"
        | "set_compression_engine" => compress::invoke(app, tool, args).await,
        "create_combo"
        | "agent_skills_list"
        | "agent_skills_get"
        | "agent_skills_coverage"
        | "radar_catalog"
        | "db_health_check"
        | "web_fetch"
        | "tool_search"
        | "oneproxy_fetch"
        | "oneproxy_rotate"
        | "oneproxy_stats" => extra::invoke(app, tool, args).await,
        "switch_combo" | "set_routing_strategy" => patch_combo(app, &s, tool, &args).await,
        "cache_flush" => {
            read(
                operations::clear(
                    State(app.clone()),
                    "/api/cache".parse()?,
                    Query(serde_json::from_value(args)?),
                )
                .await,
            )
            .await
        }
        "skills_execute" => {
            let mut v = read(skills::run(app.clone(), args).await).await?["execution"].take();
            v["duration"] = v["durationMs"].take();
            v["error"] = v["errorMessage"].take();
            Ok(v)
        }
        "web_search" | "sync_pricing" => {
            external(app, tool, args, &search::PROVIDERS, price_sync::lite_url()).await
        }
        "route_request" => {
            let mut selected = args["model"].as_str().unwrap();
            if let Some(combo) = args["combo"].as_str() {
                selected = &data::combo(&s, combo)?.name
            }
            let mut alert = false;
            if let Some(guard) = s.settings.get("mcpBudgetGuard") {
                let spent = app
                    .store
                    .run(move |db| {
                        Ok(data::costs(db, &Value::Null, uptime)?["totalCost"]
                            .as_f64()
                            .unwrap_or_default())
                    })
                    .await?;
                if spent >= guard["maxCost"].as_f64().unwrap_or(f64::MAX) {
                    match guard["action"].as_str() {
                        Some("block") => anyhow::bail!("MCP budget exceeded"),
                        Some("degrade") => {
                            selected = low_cost(app, &s, guard["degradeToTier"] == "free").await?
                        }
                        _ => alert = true,
                    }
                }
            }
            let mut result = complete(app, selected, &args["messages"]).await?;
            if alert {
                result["routing"]["budgetAlert"] = json!(true);
            }
            Ok(result)
        }
        "test_combo" => test_combo(app, &s, &args).await,
        "simulate_route" | "best_combo_for_task" => {
            super::selection::predict(app, &s, tool, &args).await
        }
        _ => {
            let active = if tool == "cache_stats" {
                server.cache.active().await
            } else {
                0
            };
            let name = tool.to_owned();
            let mut result = app
                .store
                .run(move |db| data::execute(db, &s, &name, &args, uptime, active))
                .await?;
            if tool == "get_health" {
                result["rateLimits"] = server.pace.overview().await;
            }
            Ok(result)
        }
    }
}
async fn low_cost<'a>(app: &App, s: &'a Snapshot, free: bool) -> Result<&'a str> {
    let prices = app.store.run(billing::prices).await?;
    s.combos
        .iter()
        .filter(|c| c.is_active)
        .flat_map(|c| c.models.iter())
        .filter_map(|e| {
            let model = e.pair().0;
            let (p, m) = model.split_once('/')?;
            let rate = &prices[p][m];
            let price = rate["input"].as_f64()? + rate["output"].as_f64()?;
            (!free || price == 0.).then_some((price, model))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|v| v.1)
        .ok_or_else(|| anyhow::anyhow!("No priced model in requested budget tier"))
}

async fn external(
    app: &App,
    tool: &str,
    args: Value,
    providers: &std::collections::BTreeMap<String, Value>,
    pricing_url: &str,
) -> Result<Value> {
    match tool {
        "web_search" => read(search::run(app.clone(), None, args, providers).await).await,
        "sync_pricing" => {
            ensure!(
                args["sources"]
                    .as_array()
                    .is_none_or(|a| a.iter().all(|v| v == "litellm")),
                "Unsupported source"
            );
            price_sync::pricing(app, args["dryRun"] == true, pricing_url).await
        }
        _ => anyhow::bail!("Invalid external tool"),
    }
}
#[tokio::test]
async fn search_and_pricing_tools() -> Result<()> {
    let mock=Router::new()
      .route("/web/search",get(|headers:axum::http::HeaderMap|async move {
        assert_eq!(headers["x-subscription-token"],"local-test");
        Json(json!({"web":{"results":[{"title":"Search fixture","url":"https://example.org"}]}}))
      }))
      .route("/prices",get(||async{
        Json(json!({"openai/mcp-fixture":{"mode":"chat","litellm_provider":"openai","input_cost_per_token":0.000002}}))
      }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let handle = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut registry = search::PROVIDERS.clone();
    for cfg in registry.values_mut() {
        cfg["baseUrl"] = json!(base);
    }
    let prices = format!("{base}/prices");
    let data = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let server = bootstrap::init(&data, 0)?;
    let app = build_state(
        None,
        None,
        Some(data.join("storage.sqlite").to_string_lossy().into_owned()),
        Some(server.storage.clone()),
        Some(server),
    )?;
    app.store.run(|db|{
        db.execute("INSERT INTO provider_connections(id,provider,auth_type,api_key,created_at,updated_at) VALUES('b','brave-search','apikey','local-test',datetime('now'),datetime('now'))",[])?;
        Ok(())
    }).await?;
    let results = external(
        &app,
        "web_search",
        json!({"query":"fixture","provider":"brave-search","max_results":1}),
        &registry,
        &prices,
    )
    .await?;
    assert_eq!(results["results"][0]["title"], "Search fixture");
    for dry in [true, false] {
        let sync = external(
            &app,
            "sync_pricing",
            json!({"sources":["litellm"],"dryRun":dry}),
            &registry,
            &prices,
        )
        .await?;
        assert_eq!(sync["dryRun"], dry);
        assert_eq!(sync["modelCount"], 2);
        let price = app
            .store
            .run(|db| billing::charge(db, None, "cx", "mcp-fixture", 1000000, 0).map(|v| v.amount))
            .await?;
        assert_eq!(price, if dry { 0. } else { 2. });
    }
    handle.abort();
    drop(app);
    std::fs::remove_dir_all(data)?;
    Ok(())
}
