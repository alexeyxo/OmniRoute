use super::*;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/me/sessions", get(handle))
        .route("/api/v1/me/sessions/{id}", get(handle))
        .route("/api/v1/me/sessions/{id}/messages", get(handle))
        .route("/api/v1/me/usage", get(handle))
        .route("/api/usage/om-usage", get(command))
        .route("/api/v1/quota-recoveries/{id}", get(handle).delete(handle))
}
async fn handle(
    State(app): State<App>,
    policy: Option<axum::Extension<keys::Policy>>,
    Path(params): Path<Params>,
    Query(q): Query<Params>,
    uri: Uri,
    m: Method,
    h: HeaderMap,
) -> Response {
    let recovery = uri.path().contains("/quota-recoveries/");
    let report = uri.path().ends_with("/usage");
    let mut out = app
        .store
        .clone()
        .run(move |db| {
            if report && !flags::disabled_by_default(db, "QUOTA_SELF_PANEL")? {
                return Ok(error(StatusCode::NOT_FOUND, "Not found"));
            }
            let Some(axum::Extension(p)) = policy else {
                return fail(401, "Unauthorized");
            };
            let id = params.get("id").map_or("", String::as_str);
            if recovery {
                return ticket(db, &app, id, &p.id, m);
            }
            if !report && !h.contains_key("authorization") {
                return fail(401, "Unauthorized");
            }
            let scopes: String = db.query_row(
                "SELECT coalesce(scopes,'[]') FROM api_keys WHERE id=?",
                [&p.id],
                |r| r.get(0),
            )?;
            let scopes = serde_json::from_str::<Vec<String>>(&scopes).unwrap_or_default();
            if !scopes.iter().any(|s| s == "self:usage") {
                return if report {
                    Ok(error(
                        StatusCode::FORBIDDEN,
                        "API key lacks the self:usage scope",
                    ))
                } else {
                    fail(403, "Forbidden")
                };
            }
            if report {
                return usage(db, &p.id, q.get("range").map_or("30d", String::as_str));
            }
            let connections = scopes.iter().any(|s| s == "self:account-quota");
            sessions(
                db,
                &p.id,
                id,
                &q,
                uri.path().ends_with("/messages"),
                connections,
            )
        })
        .await
        .unwrap_or_else(internal);
    if recovery {
        for (k, v) in CORS {
            out.headers_mut().insert(k, HeaderValue::from_static(v));
        }
    }
    if report {
        out.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    out
}
fn ticket(db: &Connection, app: &App, id: &str, key: &str, m: Method) -> Result<Response> {
    let Some(mut t)=rows(db,"SELECT id,api_key_id,turn_key,endpoint,state,attempt_count,next_attempt_at,expires_at,created_at,updated_at,result_ciphertext FROM quota_recovery_tickets WHERE id=? AND api_key_id=?",params![id,key])?.pop()else{return fail(404,"Recovery ticket not found")};
    if m == Method::DELETE {
        if db.execute("UPDATE quota_recovery_tickets SET state='cancelled',request_ciphertext='',result_ciphertext=NULL,updated_at=? WHERE id=? AND api_key_id=? AND state IN ('pending','needs_confirmation')",params![now(),id,key])?==0{return fail(409,"Only pending or confirmation-required tickets can be cancelled")}
        return ok(json!({"recovery":{"id":id,"state":"cancelled"}}));
    }
    let result = t
        .as_object_mut()
        .unwrap()
        .remove("resultCiphertext")
        .unwrap_or_default();
    if t["state"] == "completed" {
        let Some(v) = result
            .as_str()
            .filter(|s| s.starts_with("enc:v1:"))
            .and_then(|s| app.shared.as_ref()?.decode(s.to_owned()).ok())
        else {
            return fail(500, "Recovered response unavailable");
        };
        return Ok((
            [
                ("content-type", "application/json"),
                ("x-omniroute-recovery-state", "completed"),
            ],
            v,
        )
            .into_response());
    }
    status(
        if t["state"] == "pending" || t["state"] == "running" {
            202
        } else {
            200
        },
        json!({"recovery":t}),
    )
}
fn shape(r: &mut Value, connections: bool, detail: bool) {
    let n = |k: &str| r[k].as_i64().unwrap_or(0);
    let a = n("tokensInput");
    let b = n("tokensOutput");
    let mut t = json!({"input":a,"output":b,"cacheRead":n("tokensCacheRead"),"cacheCreation":n("tokensCacheCreation"),"reasoning":n("tokensReasoning"),"uncachedInput":(a-n("tokensCacheRead")-n("tokensCacheCreation")).max(0)});
    if !detail {
        t["total"] = json!(a + b)
    } else {
        r["success"] = json!(r["success"] == 1)
    }
    r.as_object_mut()
        .unwrap()
        .retain(|k, _| !(k.starts_with("tokens") || !connections && k.ends_with("onnectionId")));
    r["tokens"] = t
}
fn sessions(
    db: &Connection,
    key: &str,
    id: &str,
    q: &Params,
    messages: bool,
    connections: bool,
) -> Result<Response> {
    let num = |k: &str, d: i64| q.get(k).map_or(d, |s| s.parse().unwrap_or(-1));
    let limit = num("limit", if messages { 50 } else { 20 });
    let offset = num("offset", 0);
    let cursor = num("cursor", 0);
    let invalid = || fail(400, "Invalid query parameters");
    if !(1..=100).contains(&limit) || offset < 0 || (q.contains_key("cursor") && cursor < 1) {
        return invalid();
    }
    let asc = match q.get("order").map(String::as_str) {
        None => messages,
        Some("asc") => true,
        Some("desc") => false,
        _ => return invalid(),
    };
    let order = if asc { "ASC" } else { "DESC" };
    if id.is_empty() {
        let sort = match q.get("sort").map(String::as_str) {
            None | Some("lastSeen") => "last_seen_at",
            Some("firstSeen") => "first_seen_at",
            Some("requests") => "request_count",
            Some("tokens") => "(tokens_input+tokens_output)",
            Some("cost") => "cost_usd",
            _ => return invalid(),
        };
        let mut cond = "api_key_id=?".to_string();
        let mut args = vec![key.to_owned()];
        for (name, expr) in [
            ("project", "project_name="),
            ("client", "client="),
            ("clientSessionId", "client_session_id="),
            ("from", "last_seen_at>="),
            ("to", "last_seen_at<="),
        ] {
            if let Some(s) = q.get(name) {
                if s.trim().is_empty()
                    || name == "clientSessionId" && s.len() > 128
                    || matches!(name, "from" | "to")
                        && chrono::DateTime::parse_from_rfc3339(s).is_err()
                {
                    return invalid();
                }
                cond.push_str(&format!(" AND {expr}?"));
                args.push(s.trim().to_owned())
            }
        }
        let total: i64 = db.query_row(
            &format!("SELECT count(*) FROM agent_sessions WHERE {cond}"),
            rusqlite::params_from_iter(&args),
            |r| r.get(0),
        )?;
        let mut list = rows(
            db,
            &format!(
                "SELECT * FROM agent_sessions WHERE {cond} ORDER BY {sort} {order},id LIMIT {limit} OFFSET {offset}"
            ),
            rusqlite::params_from_iter(&args),
        )?;
        for s in &mut list {
            shape(s, connections, false)
        }
        return ok(json!({"sessions":list,"total":total,"limit":limit,"offset":offset}));
    }
    let Some(mut s) = rows(
        db,
        "SELECT * FROM agent_sessions WHERE api_key_id=? AND id=?",
        params![key, id],
    )?
    .pop() else {
        return fail(404, "Session not found");
    };
    if messages {
        let cmp = if asc { ">" } else { "<" };
        let mut items = rows(
            db,
            &format!(
                "SELECT id,session_id,api_key_id,timestamp,provider,model,success,user_text user,assistant_text assistant,tool_names tools,truncated FROM agent_session_messages WHERE session_id=?1 AND api_key_id=?2 AND (?3=0 OR id {cmp} ?3) ORDER BY id {order} LIMIT ?4"
            ),
            params![id, key, cursor, limit + 1],
        )?;
        let next = if items.len() > limit as usize {
            items.pop();
            items.last().unwrap()["id"].clone()
        } else {
            Value::Null
        };
        for r in &mut items {
            r["success"] = json!(r["success"] == 1);
            r["truncated"] = json!(r["truncated"] == 1);
            r["tools"] = json!(
                serde_json::from_str::<Vec<String>>(r["tools"].as_str().unwrap_or_default())
                    .unwrap_or_default()
            )
        }
        return ok(
            json!({"sessionId":id,"capturing":flags::disabled_by_default(db,"AGENT_SESSION_MESSAGES_ENABLED")?,"messages":items,"nextCursor":next}),
        );
    }
    shape(&mut s, connections, false);
    let mut items = rows(
        db,
        "SELECT id,timestamp,provider,model,tokens_input,tokens_output,tokens_cache_read,tokens_cache_creation,tokens_reasoning,latency_ms,ttft_ms,status,success,connection_id FROM usage_history WHERE api_key_id=? AND agent_session_id=? ORDER BY timestamp DESC,id DESC LIMIT 50",
        params![key, id],
    )?;
    for r in &mut items {
        shape(r, connections, true)
    }
    ok(json!({"session":s,"recentRequests":items}))
}
fn usage(db: &Connection, key: &str, range: &str) -> Result<Response> {
    if !matches!(range, "1d" | "7d" | "30d" | "90d") {
        return Ok(bad("Invalid range"));
    }
    let days = range.trim_end_matches('d').parse::<i64>()?;
    let at = chrono::Utc::now();
    let to = at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let from =
        (at - chrono::Duration::days(days)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let base = " FROM usage_history u LEFT JOIN native_cost c ON c.usage_id=u.id WHERE api_key_id=? AND timestamp>=? AND timestamp<=?";
    let cost = "coalesce(sum(coalesce(u.provider_cost_usd,u.calculated_cost_usd,c.cost,0)),0) cost_usd,coalesce(sum(coalesce(u.calculated_cost_usd,u.provider_cost_usd,c.cost,0)),0) list_price_usd,coalesce(sum(tokens_input+tokens_output),0) total_tokens";
    let counts = format!(
        "{cost},count(*) requests,coalesce(sum(tokens_input),0) prompt_tokens,coalesce(sum(tokens_output),0) completion_tokens"
    );
    let metrics = format!(
        "{counts},coalesce(round(avg(latency_ms),2),0) avg_latency_ms,coalesce(round(100*avg(success),2),0) success_rate_pct"
    );
    let query = |fields: &str, group: &str| {
        rows(
            db,
            &format!("SELECT {fields}{base} {group}"),
            params![key, from, to],
        )
    };
    let summary=query(&format!("{metrics},coalesce(sum(success),0) successful_requests,count(distinct model) unique_models,min(timestamp) first_request,max(timestamp) last_request"),"")?.pop();
    let daily = query(
        &format!("substr(timestamp,1,10) date,{counts}"),
        "GROUP BY date ORDER BY date",
    )?;
    let daily_models = query(
        &format!("substr(timestamp,1,10) date,model,{cost}"),
        "GROUP BY date,model ORDER BY date,model",
    )?;
    let mut models = query(
        &format!("provider,model,{metrics},max(timestamp) last_used"),
        "GROUP BY provider,model ORDER BY requests DESC,model LIMIT 51",
    )?;
    let truncated = models.len() > 50;
    models.truncate(50);
    let providers = query(
        &format!("provider,{metrics}"),
        "GROUP BY provider ORDER BY requests DESC,provider",
    )?;
    let retention = getv(db, "settings", "database")?["retention"]["usageHistory"]
        .as_i64()
        .filter(|n| *n > 0)
        .unwrap_or(30);
    ok(
        json!({"range":range,"generatedAt":to,"coverage":{"from":from,"to":to,"retentionDays":retention,"truncatedByRetention":days>retention},"summary":summary,"daily":daily,"dailyByModel":daily_models,"byModel":models,"byModelTruncated":truncated,"byProvider":providers}),
    )
}

async fn command(
    State(app): State<App>,
    policy: Option<axum::Extension<keys::Policy>>,
    Query(q): Query<Params>,
) -> Response {
    let json = q
        .get("format")
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("json"));
    let mut r = app.store.run(move |db| {
            let denied = |n: u16, msg: &'static str| {
                if json {
                    status(n, json!({"allowed":false,"error":{"message":msg}}))
                } else {
                    Ok((StatusCode::from_u16(n).unwrap(), msg).into_response())
                }
            };
            let Some(axum::Extension(k)) = policy else {
                return denied(401, "Usage command requires an authenticated API key.");
            };
            let enabled: bool = db.query_row(
                "SELECT allow_usage_command FROM api_keys WHERE id=?",
                [&k.id],
                |r| r.get(0),
            )?;
            if !enabled {
                return denied(403, "Usage command is disabled for this API key.");
            }
            let Some(key) = account::key_record(db, &k.id)? else {
                return denied(401, "Usage command requires an authenticated API key.");
            };
            let personal = if key["usageLimitEnabled"] == 1 {
                account::limits(db, &k.id, &key)?
            } else {
                Value::Null
            };
            let mut providers = vec![];
            if key["scopes"]
                .as_array()
                .is_some_and(|a| a.iter().any(|s| s == "self:account-quota" || s == "manage"))
            {
                let allowed = key["allowedConnections"].to_string();
                providers = rows(
                    db,
                    "SELECT c.provider,c.id connection_id,s.window_key,s.remaining_percentage,s.next_reset_at FROM provider_connections c JOIN quota_snapshots s ON s.connection_id=c.id WHERE c.is_active=1 AND (json_array_length(?1)=0 OR c.id IN (SELECT value FROM json_each(?1))) AND s.id=(SELECT max(id) FROM quota_snapshots WHERE connection_id=c.id AND window_key=s.window_key) ORDER BY s.created_at DESC LIMIT 100",
                    [allowed],
                )?;
            }
            let selected = providers
                .iter()
                .find(|item| q.get("provider").is_none_or(|x| item["provider"] == *x));
            if json {
                return ok(
                    json!({"allowed":true,"personal":personal,"provider":selected,"providers":providers}),
                );
            }
            let mut lines = vec![];
            for window in ["daily", "weekly", "fiveHour"] {
                if let Some(limit) = personal[format!("{window}LimitUsd")].as_f64() {
                    let spent = personal[format!("{window}SpentUsd")]
                        .as_f64()
                        .unwrap_or_default();
                    lines.push(format!("{window}: {:.1}% used", spent / limit * 100.))
                }
            }
            if lines.is_empty() {
                lines.push("No personal usage limits configured for this API key.".to_string())
            }
            if let Some(v) = selected {
                lines.push(format!(
                    "\nProvider quota\n{} {}: {}% remaining",
                    v["provider"].as_str().unwrap_or_default(),
                    v["windowKey"].as_str().unwrap_or_default(),
                    v["remainingPercentage"]
                ))
            }
            Ok(format!("Personal quota\n{}", lines.join("\n")).into_response())
    }).await.unwrap_or_else(internal);
    r.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    r
}
