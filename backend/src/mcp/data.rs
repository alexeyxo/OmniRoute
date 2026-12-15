use super::*;
pub(super) fn costs(db: &Connection, args: &Value, uptime: u64) -> Result<Value> {
    let period = args["period"].as_str().unwrap_or("session");
    let seconds = match period {
        "day" => 86400,
        "week" => 7 * 86400,
        "month" => 30 * 86400,
        _ => uptime,
    };
    let source = "FROM native_usage_totals u WHERE unixepoch(u.timestamp)>=unixepoch()-?1";
    let sums=rows(db,&format!("SELECT coalesce(sum(requests),0) requests,total(cost) cost,coalesce(sum(tokens_input),0) prompt,coalesce(sum(tokens_output),0) completion {source}"),[seconds])?.pop().unwrap();
    let providers = rows(
        db,
        &format!(
            "SELECT provider name,total(cost) cost,coalesce(sum(requests),0) requests {source} GROUP BY provider ORDER BY cost DESC"
        ),
        [seconds],
    )?;
    let models = rows(
        db,
        &format!(
            "SELECT model,total(cost) cost,coalesce(sum(requests),0) requests {source} GROUP BY model ORDER BY cost DESC"
        ),
        [seconds],
    )?;
    Ok(
        json!({"period":period,"totalCost":sums["cost"],"requestCount":sums["requests"],"tokenCount":{"prompt":sums["prompt"],"completion":sums["completion"]},"byProvider":providers,"byModel":models,"budget":{"limit":null,"remaining":null}}),
    )
}

pub(super) fn combo<'a>(s: &'a Snapshot, id: &str) -> Result<&'a routing::Combo> {
    s.combos
        .iter()
        .find(|c| c.id == id || c.name == id)
        .ok_or_else(|| anyhow::anyhow!("Unknown combo"))
}
fn metrics(db: &Connection, name: &str) -> Result<Value> {
    let mut result=rows(db,"SELECT count(*) requests,coalesce(avg(status BETWEEN 200 AND 299),0) success_rate,coalesce(avg(duration),0) avg_latency,total(e.cost) cost_total,count(*) FILTER(WHERE e.attempt>0) fallback_count FROM call_logs l LEFT JOIN native_route_events e ON l.id=e.call_id WHERE combo_name=?",[name])?.pop().unwrap();
    result["byProvider"] = json!(rows(
        db,
        "SELECT provider,count(*) requests,avg(status BETWEEN 200 AND 299) success_rate,avg(duration) avg_latency FROM call_logs WHERE combo_name=? GROUP BY provider",
        [name]
    )?);
    Ok(result)
}
pub(super) fn provider_metrics(db: &Connection, name: &str) -> Result<Value> {
    let mut r=rows(db,"SELECT count(*) request_count,coalesce(avg(success),1) success_rate,coalesce(avg(1-success),0) error_rate,coalesce(avg(latency_ms),0) avg_latency_ms FROM usage_history WHERE provider=?",[name])?.pop().unwrap();
    let latencies = rows(
        db,
        "SELECT latency_ms FROM (SELECT latency_ms FROM usage_history WHERE provider=? ORDER BY id DESC LIMIT 1000) ORDER BY latency_ms",
        [name],
    )?;
    for p in [50usize, 95, 99] {
        let index = (p * latencies.len()).div_ceil(100).saturating_sub(1);
        r[format!("p{p}LatencyMs")] = latencies
            .get(index)
            .map_or(json!(0), |v| v["latencyMs"].clone());
    }
    let conn=rows(db,"SELECT c.last_error,coalesce(b.state,'CLOSED') breaker FROM provider_connections c LEFT JOIN domain_circuit_breakers b ON b.name=c.id WHERE provider=? ORDER BY c.last_error_at DESC LIMIT 1",[name])?.pop().unwrap_or_default();
    r["provider"] = json!(name);
    r["lastError"] = conn["lastError"].clone();
    r["circuitBreakerState"] = json!(conn["breaker"].as_str().unwrap_or("CLOSED"));
    r["quotaInfo"]=rows(db,"SELECT 100-remaining_percentage used,100 total,next_reset_at reset_at FROM quota_snapshots WHERE provider=? ORDER BY created_at DESC LIMIT 1",[name])?.pop().unwrap_or(json!({"used":0,"total":null,"resetAt":null}));
    Ok(r)
}
fn memory(db: &Connection, tool: &str, a: &Value) -> Result<Value> {
    let owner = a["apiKeyId"].as_str().unwrap();
    let kind = a["type"].as_str();
    match tool {
        "memory_add" => {
            let id = uuid::Uuid::new_v4().to_string();
            let metadata = a.get("metadata").cloned().unwrap_or(json!({}));
            db.execute("INSERT INTO memories(id,api_key_id,session_id,type,key,content,metadata) VALUES(?,?,?,?,?,?,?)",params![id,owner,a["sessionId"].as_str().unwrap_or(""),kind,a["key"].as_str(),a["content"].as_str(),metadata.to_string()])?;
            let memory = rows(db, "SELECT * FROM memories WHERE id=?", [id])?.pop();
            Ok(
                json!({"success":true,"data":{"memory":memory,"message":"Memory created successfully"}}),
            )
        }
        "memory_clear" => {
            let date = a["olderThan"]
                .as_str()
                .map(chrono::DateTime::parse_from_rfc3339)
                .transpose()?
                .map(|d| d.to_rfc3339());
            let n=db.execute("DELETE FROM memories WHERE api_key_id=?1 AND (?2 IS NULL OR type=?2) AND (?3 IS NULL OR julianday(created_at)<julianday(?3))",params![owner,kind,date])?;
            Ok(
                json!({"success":true,"data":{"deletedCount":n,"message":format!("Cleared {n} memories")}}),
            )
        }
        _ => {
            let limit = a["limit"].as_u64().unwrap_or(100);
            let budget = a["maxTokens"].as_u64().unwrap_or(2000);
            let mut entries = rows(
                db,
                "SELECT * FROM memories WHERE api_key_id=?1 AND (?2 IS NULL OR type=?2) AND (expires_at IS NULL OR julianday(expires_at)>julianday('now')) AND (?3 IS NULL OR instr(lower(content),lower(?3)) OR instr(lower(key),lower(?3))) AND length(content)<=?4 ORDER BY created_at DESC,rowid DESC LIMIT ?5",
                params![owner, kind, a["query"].as_str(), budget * 4, limit],
            )?;
            let mut used = 0;
            entries.retain(|v| {
                let cost = (v["content"]
                    .as_str()
                    .unwrap_or_default()
                    .encode_utf16()
                    .count() as u64)
                    .div_ceil(4);
                if used + cost > budget {
                    return false;
                }
                used += cost;
                true
            });
            Ok(
                json!({"success":true,"data":{"memories":entries,"count":entries.len(),"totalTokens":used}}),
            )
        }
    }
}
fn skills(db: &Connection, tool: &str, args: &Value) -> Result<Value> {
    let key = args["apiKeyId"].as_str();
    match tool {
        "skills_enable" => {
            let id = args["skillId"].as_str();
            let enabled = args["enabled"].as_bool();
            ensure!(db.execute("UPDATE skills SET enabled=?1,mode=CASE WHEN ?1 THEN 'on' ELSE 'off' END,updated_at=datetime('now') WHERE id=?2 AND api_key_id=?3",params![enabled,id,key])?==1,"Skill not found");
            Ok(json!({"success":true,"skillId":id,"enabled":enabled}))
        }
        "skills_executions" => {
            let executions = rows(
                db,
                "SELECT id,skill_id,status,duration_ms duration,error_message error,created_at FROM skill_executions WHERE (?1 IS NULL OR api_key_id=?1) ORDER BY created_at DESC,rowid DESC LIMIT ?2",
                params![key, args["limit"].as_u64().unwrap_or(50)],
            )?;
            Ok(json!({"executions":executions,"count":executions.len()}))
        }
        _ => {
            let mut skills = rows(
                db,
                "SELECT id,name,version,description,enabled,created_at FROM skills WHERE (?1 IS NULL OR api_key_id=?1) AND (?2 IS NULL OR instr(name,?2)>0) AND (?3 IS NULL OR enabled=?3) ORDER BY name",
                params![key, args["name"].as_str(), args["enabled"].as_bool()],
            )?;
            for v in &mut skills {
                v["enabled"] = json!(v["enabled"] == true || v["enabled"] == 1);
            }
            Ok(json!({"skills":skills,"count":skills.len()}))
        }
    }
}
fn state(db: &Connection, s: &Snapshot, uptime: u64) -> Result<Value> {
    let c = costs(db, &Value::Null, uptime)?;
    let top = |list: &str, id: &str, label: &str| {
        let mut v = c[list].as_array().unwrap().clone();
        v.sort_by_key(|x| std::cmp::Reverse(x["requests"].as_u64()));
        v.into_iter()
            .take(5)
            .map(|r| json!({(label):r[id],"count":r["requests"]}))
            .collect::<Vec<_>>()
    };
    let (errors,fallbacks):(u64,u64)=db.query_row("SELECT count(*) FILTER(WHERE l.status>=400),count(*) FILTER(WHERE e.attempt>0) FROM call_logs l LEFT JOIN native_route_events e ON l.id=e.call_id WHERE unixepoch(l.timestamp)>=unixepoch()-?",[uptime],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let guard = s
        .settings
        .get("mcpBudgetGuard")
        .map(|g| budget(g, c["totalCost"].as_f64().unwrap_or(0.)));
    Ok(
        json!({"sessionStart":chrono::Utc::now()-chrono::Duration::seconds(uptime as i64),"duration":format!("{uptime}s"),"requestCount":c["requestCount"],"costTotal":c["totalCost"],"tokenCount":c["tokenCount"],"topModels":top("byModel","model","model"),"topProviders":top("byProvider","name","provider"),"errors":errors,"fallbacks":fallbacks,"budgetGuard":guard}),
    )
}
fn budget(g: &Value, spent: f64) -> Value {
    let max = g["maxCost"].as_f64().unwrap_or_default();
    let left = (max - spent).max(0.);
    json!({"active":true,"budgetTotal":max,"spent":spent,"remaining":left,"action":g["action"],"status":if left<=0.{"exceeded"}else if left<max*0.2{"warning"}else{"active"}})
}
pub(super) fn execute(
    db: &Connection,
    s: &Snapshot,
    tool: &str,
    a: &Value,
    uptime: u64,
    active: usize,
) -> Result<Value> {
    let id = a["comboId"].as_str().unwrap_or_default();
    match tool {
        "get_health" => Ok(
            json!({"status":"healthy","version":env!("CARGO_PKG_VERSION"),"uptime":format!("{uptime}s"),"totalRequests":db.query_row("SELECT count(*) FROM usage_history",[],|r|r.get::<_,i64>(0))?,"circuitBreakers":rows(db,"SELECT * FROM domain_circuit_breakers",[])?,"cacheStats":cache::stats(db)?}),
        ),
        "list_combos" => {
            let mut combos = dashboard::combo_rows(db)?;
            for c in &mut combos {
                c["enabled"] = json!(c["isActive"] != false);
                if a["includeMetrics"] == true {
                    c["metrics"] = metrics(db, c["name"].as_str().unwrap())?;
                }
            }
            Ok(json!({"combos":combos}))
        }
        "get_combo_metrics" => metrics(db, &combo(s, id)?.name),
        "check_quota" => resilience::quota(db, &serde_json::from_value(a.clone())?),
        "cost_report" => costs(db, a, uptime),
        "get_session_snapshot" => state(db, s, uptime),
        "get_provider_metrics" => provider_metrics(db, a["provider"].as_str().unwrap()),
        "cache_stats" => Ok(
            json!({"semanticCache":cache::stats(db)?,"promptCache":reports::prompt_metrics(db)?,"idempotency":{"activeKeys":active,"windowMs":cache::window(&s.settings).as_millis()}}),
        ),
        "set_budget_guard" => {
            let spent = costs(db, &Value::Null, uptime)?["totalCost"]
                .as_f64()
                .unwrap_or(0.);
            native::put(db, "settings", "mcpBudgetGuard", a)?;
            Ok(budget(a, spent))
        }
        "set_resilience_profile" => {
            let settings = &CATALOG["RESILIENCE_PROFILES"][a["profile"].as_str().unwrap()];
            ensure!(settings.is_object(), "Unknown profile");
            let tx = db.unchecked_transaction()?;
            resilience::apply_profile(&tx, settings)?;
            tx.commit()?;
            Ok(json!({"applied":true,"profile":a["profile"],"settings":settings}))
        }
        "list_models_catalog" => {
            let mut models = s.routes.catalog(&s.combos);
            models.retain_mut(|m| {
                m["provider"] = m["owned_by"].clone();
                m["capabilities"] = json!([m["type"].as_str().unwrap_or("chat")]);
                m["status"] = json!("available");
                a.get("provider").is_none_or(|p| *p == m["provider"])
                    && a.get("capability")
                        .is_none_or(|c| *c == m["capabilities"][0])
            });
            Ok(json!({"models":models,"source":"local_catalog"}))
        }
        "explain_route" => {
            let id = a["requestId"].as_str().unwrap();
            let r=rows(db,"SELECT l.combo_name combo_used,l.model model_used,l.provider provider_selected,l.requested_model,l.status,l.duration,coalesce(e.attempt,0) fallbacks_triggered,e.cost FROM call_logs l LEFT JOIN native_route_events e ON e.call_id=l.id WHERE l.id=?",[id])?.pop().ok_or_else(||anyhow::anyhow!("Unknown request"))?;
            Ok(
                json!({"requestId":id,"decision":r,"explanation":format!("{} via {} (HTTP {})",r["modelUsed"],r["providerSelected"],r["status"])}),
            )
        }
        t if t.starts_with("memory_") => memory(db, t, a),
        t if t.starts_with("skills_") => skills(db, t, a),
        _ => anyhow::bail!("Unsupported tool"),
    }
}
