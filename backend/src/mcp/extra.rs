use super::*;
use axum::extract::Query;
use run::read;
fn search(args: &Value) -> Value {
    let query = args["query"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let mut hits = vec![];
    if !query.is_empty() {
        for t in scoped_tools(None) {
            let name = t["name"].as_str().unwrap_or_default();
            if name == "omniroute_tool_search" {
                continue;
            }
            let Some(sig) = CATALOG["signatures"].get(name) else {
                continue;
            };
            let desc = t["description"].as_str().unwrap_or_default().to_lowercase();
            let mut score =
                25 * usize::from(name.contains(&query)) + 20 * usize::from(desc.contains(&query));
            for token in query.split_whitespace() {
                score += 6 * name.matches(token).count() + 3 * desc.matches(token).count();
            }
            if score > 0 {
                hits.push((std::cmp::Reverse(score),name.to_owned(),json!({"name":name,"description":t["description"],"scopes":t["scopes"],"signature":sig})))
            }
        }
    }
    hits.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    hits.truncate(args["limit"].as_u64().unwrap_or(8).clamp(1, 25) as usize);
    json!({"query":args["query"],"count":hits.len(),"tools":hits.into_iter().map(|(_,_,v)|v).collect::<Vec<_>>()})
}
fn radar_view(raw: Value, args: &Value) -> Result<Value> {
    let mut meta = Value::Null;
    let m = &raw["meta"];
    if ["version", "tier", "fetchedAt"]
        .iter()
        .all(|k| m[*k].is_string())
    {
        meta = json!({"version":m["version"],"tier":m["tier"],"fetchedAt":m["fetchedAt"]});
        if m["olderThanRelease"].is_boolean() {
            meta["olderThanRelease"] = m["olderThanRelease"].clone();
        }
    }
    let mut models = vec![];
    for row in raw["entries"].as_array().into_iter().flatten() {
        let text = |k: &str| row[k].as_str().unwrap_or("").trim();
        let provider = text("provider");
        let model = text("modelId");
        if provider.is_empty()
            || model.is_empty()
            || (args["enabledOnly"] != false && row["enabled"] == false)
            || ["provider", "familyId"].iter().any(|k| {
                args[*k].as_str().is_some_and(|s| {
                    !s.trim().is_empty() && !text(k).eq_ignore_ascii_case(s.trim())
                })
            })
        {
            continue;
        }
        let mut limits = Value::Null;
        let mut caps = Value::Null;
        if row["limits"].as_object().is_some_and(|o| !o.is_empty()) {
            for k in ["rpm", "rpd", "tpm", "tpd"] {
                limits[k] = row["limits"][k].clone()
            }
        }
        if row["capabilities"]
            .as_object()
            .is_some_and(|o| !o.is_empty())
        {
            for k in ["tools", "vision", "thinking"] {
                caps[k] = json!(row["capabilities"][k] == true)
            }
        }
        let number = |k: &str| {
            if row[k].as_f64().is_some_and(|n| n >= 0.) {
                row[k].clone()
            } else {
                json!(0)
            }
        };
        models.push(json!({"provider":provider,"modelId":model,"displayName":row["displayName"].as_str().unwrap_or(model),"familyId":row["familyId"].as_str(),
        "quota":{"monthlyTokens":number("monthlyTokens"),"creditTokens":number("creditTokens"),"freeType":row["freeType"].as_str().unwrap_or("unknown"),"limits":limits},
        "capabilities":caps,"enabled":row["enabled"]!=false,"origin":match text("origin"){"local"|"radar"=>text("origin"),_=>"baseline"},"disabledBy":(row["disabledBy"]=="radar").then_some("radar")}));
    }
    let collator = icu_collator::Collator::try_new(Default::default(), Default::default())
        .map_err(|_| anyhow::anyhow!("Collation unavailable"))?;
    models.sort_by(|a, b| {
        let cmp = |k: &str| collator.compare(a[k].as_str().unwrap(), b[k].as_str().unwrap());
        cmp("provider").then_with(|| cmp("modelId"))
    });
    Ok(json!({"meta":meta,"models":models}))
}
fn proxies(db: &Connection, args: &Value, stats: bool) -> Result<Value> {
    if stats {
        let mut summary=rows(db,"SELECT count(*) total,coalesce(sum(in_pool),0) active, avg(quality_score) avg_quality,max(last_validated) last_validated FROM free_proxies",[])?.pop().unwrap();
        summary["byProtocol"] = json!(rows(
            db,
            "SELECT type AS protocol,count(*) count FROM free_proxies GROUP BY type",
            []
        )?);
        summary["byCountry"] = json!(rows(
            db,
            "SELECT country_code,count(*) count FROM free_proxies GROUP BY country_code",
            []
        )?);
        let last = dashboard::values(db, "freeProxySync")?;
        return Ok(
            json!({"stats":summary,"status":{"lastSyncSuccess":last.get("lastSyncSuccess").and_then(Value::as_bool).unwrap_or(false),"lastSyncError":last.get("lastSyncError"),"lastSyncAt":last.get("lastSyncAt"),"lastSyncCount":last.get("lastSyncCount").and_then(Value::as_u64).unwrap_or_default(),"consecutiveFailures":last.get("consecutiveFailures").and_then(Value::as_u64).unwrap_or_default()}}),
        );
    }
    let limit = args["limit"].as_u64().unwrap_or(50).clamp(1, 500);
    let mut items = rows(
        db,
        "SELECT id,host,port,type,country_code,quality_score,latency_ms,anonymity,count(*) over() total FROM free_proxies WHERE (?1 IS NULL OR type=?1) AND (?2 IS NULL OR country_code=?2) AND coalesce(quality_score,0)>=?3 ORDER BY quality_score DESC,id LIMIT ?4",
        params![
            args["protocol"].as_str(),
            args["countryCode"].as_str(),
            args["minQuality"].as_f64().unwrap_or_default(),
            limit
        ],
    )?;
    let total = items
        .first()
        .and_then(|v| v["total"].as_u64())
        .unwrap_or_default();
    for item in &mut items {
        item.as_object_mut().unwrap().remove("total");
        item["status"] = json!("active");
        item["googleAccess"] = json!(false);
    }
    Ok(json!({"items":items,"total":total}))
}
pub(super) async fn invoke(app: &App, tool: &str, args: Value) -> Result<Value> {
    match tool {
        "tool_search" => {
            ensure!(
                args["query"].as_str().is_some_and(|q| q.len() <= 4096),
                "Tool search query too long"
            );
            Ok(search(&args))
        }
        "agent_skills_list" => {
            let q = ["area", "category"]
                .iter()
                .filter_map(|k| Some((k.to_string(), args[*k].as_str()?.to_owned())))
                .collect();
            read(agents::catalog::list(Query(q)).await).await
        }
        "agent_skills_coverage" => Ok(agents::catalog::report()),
        "agent_skills_get" => agents::catalog::skill(args["id"].as_str().unwrap_or_default()).await,
        "create_combo" => {
            let mut args = args;
            for step in args["models"]
                .as_array_mut()
                .ok_or_else(|| anyhow::anyhow!("Missing models"))?
            {
                let provider = step["provider"].as_str().unwrap_or_default().trim();
                let model = step["model"].as_str().unwrap_or_default().trim();
                ensure!(
                    !provider.is_empty() && !provider.contains('/') && !model.is_empty(),
                    "Invalid combo target"
                );
                let prefix = format!("{provider}/");
                if !model.starts_with(&prefix) {
                    step["model"] = json!(format!("{prefix}{model}"));
                }
            }
            let req = axum::http::Request::post("/api/combos")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(args.to_string()))?;
            read(admin::change_combo(State(app.clone()), req).await).await
        }
        "web_fetch" => read(native::web(State(app.clone()), None, None, Json(args)).await).await,
        "radar_catalog" => radar_view(app.store.run(radar::load_catalog).await?, &args),
        "db_health_check" => {
            let dir = app.server.as_ref().unwrap().data.clone();
            app.store
                .run(move |db| database::health(db, &dir, args["autoRepair"] == true))
                .await
        }
        "oneproxy_rotate" => {
            // Read only entries promoted by the operator. No sync or network I/O.
            let strategy = args["strategy"].as_str().unwrap_or("quality");
            let items = app
                .store
                .run(|db| {
                    rows(db,
                "SELECT f.id,f.host,f.port,f.type,f.country_code,f.quality_score,f.latency_ms
                 FROM free_proxies f JOIN proxy_registry p ON p.id=f.pool_proxy_id
                 WHERE f.in_pool=1 AND f.source IN ('1proxy','oneproxy') AND p.status='active'
                   AND p.host=f.host AND p.port=f.port AND p.type=f.type
                 ORDER BY f.quality_score DESC, f.latency_ms IS NULL, f.latency_ms, f.id",[])
                })
                .await?;
            ensure!(
                !items.is_empty(),
                "No active OneProxy entries in the local pool"
            );
            let index = match strategy {
                "quality" => 0,
                "random" => rand::random_range(0..items.len()),
                "sequential" => {
                    let mut counters = app.counters.lock().await;
                    let next = counters.oneproxy_cursor % items.len();
                    counters.oneproxy_cursor = (next + 1) % items.len();
                    next
                }
                _ => anyhow::bail!("Invalid rotation strategy"),
            };
            let mut selected = items.into_iter().nth(index).unwrap();
            for field in ["qualityScore", "latencyMs", "countryCode"] {
                if selected.get(field).is_none() {
                    selected[field] = Value::Null;
                }
            }
            Ok(selected)
        }
        "oneproxy_fetch" | "oneproxy_stats" => {
            let stats = tool == "oneproxy_stats";
            app.store.run(move |db| proxies(db, &args, stats)).await
        }
        _ => anyhow::bail!("Unexpected tool"),
    }
}
