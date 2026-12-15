use super::*;
pub(super) async fn docs() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300, s-maxage=300"),
            ("x-robots-tag".parse().unwrap(), "noindex"),
        ],
        CATALOG["docs"].as_str().unwrap(),
    )
        .into_response()
}
pub(super) async fn health(
    State(app): State<App>,
    uri: Uri,
    policy: Option<axum::Extension<keys::Policy>>,
    method: Method,
) -> Response {
    if method == Method::HEAD {
        return ([(header::CONTENT_TYPE, "application/json")], "").into_response();
    }
    let s = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let locks = app
        .server
        .as_ref()
        .unwrap()
        .model_locks
        .lock()
        .await
        .observations();
    let mut out = vec![];
    let mut known = BTreeSet::<String>::new();
    let observed = now();
    let entry = |id: &str, state: &str| json!({"id":id,"state":state,"observed_at":observed,"none_honored":null,"none_sample_size":0,"none_window_hours":positive("NONE_HONORED_WINDOW_HOURS",24)});
    for row in visible_models(&s, policy.as_deref()) {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        if !known.insert(id.to_owned()) {
            continue;
        }
        let owner = row["owned_by"].as_str().unwrap_or_default();
        let (prefix, raw) = id.split_once('/').unwrap_or((owner, id));
        let mut eligible = 0;
        let mut cooling = vec![];
        for p in &s.routes.providers {
            if p.id != owner && p.alias != prefix {
                continue;
            }
            if policy.as_ref().is_some_and(|key| {
                !key.connections.is_empty()
                    && p.connection
                        .as_ref()
                        .is_none_or(|id| !key.connections.contains(id))
            }) {
                continue;
            }
            eligible += 1;
            if let Some(n) = locks["items"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| {
                    r["provider"] == p.id
                        && r["model"] == raw
                        && r["connectionId"].as_str() == p.connection.as_deref()
                })
                .and_then(|r| r["remainingMs"].as_u64())
            {
                cooling.push(n)
            }
        }
        let mut data = entry(id, "ok");
        if eligible > 0 && cooling.len() == eligible {
            data["state"] = "cooling".into();
            data["retry_after"] = json!(cooling.into_iter().min())
        }
        out.push(data);
    }
    if let Ok(u) = reqwest::Url::parse(&format!("http://localhost{uri}")) {
        for (_, ids) in u.query_pairs().filter(|(k, _)| k == "ids") {
            for id in ids.split(',').map(str::trim).filter(|id| !id.is_empty()) {
                if known.insert(id.to_owned()) {
                    out.push(entry(id, "unknown"))
                }
            }
        }
    }
    (CORS, Json(json!({"object":"list","data":out}))).into_response()
}
fn inventory(db: &Connection) -> Result<Response> {
    let settings = dashboard::values(db, "settings")?;
    let mut v = CATALOG["inventory"].clone();
    if let Some(enabled) = settings
        .get("localOnlyManageScopeBypassEnabled")
        .and_then(Value::as_bool)
    {
        v["bypassEnabled"] = enabled.into()
    }
    if let Some(p) = settings
        .get("localOnlyManageScopeBypassPrefixes")
        .and_then(Value::as_array)
    {
        v["bypassPrefixes"] = json!(p.iter().filter(|v| v.is_string()).collect::<Vec<_>>())
    }
    let origins = env::var("CORS_ALLOWED_ORIGINS").unwrap_or_default();
    v["cors"] = json!({"allowAll":env::var("CORS_ALLOW_ALL").is_ok_and(|x|matches!(x.as_str(),"true"|"1")),"allowedOrigins":origins.split(',').map(str::trim).filter(|s|!s.is_empty()).collect::<BTreeSet<_>>()});
    ok(v)
}
fn cli_status(db: &Connection, i: &Input) -> Result<Response> {
    let batch = i.path().ends_with("all-statuses");
    let root = cli::cli_root()?;
    let filter = i.query("tool");
    let dates = dashboard::values(db, "cliToolLastConfig")?;
    let mut statuses = json!({});
    let mut tools = vec![];
    for t in CATALOG["tools"].as_array().unwrap() {
        let id = t["id"].as_str().unwrap();
        if (batch && t["batch"] != true) || (!batch && !filter.is_empty() && filter != id) {
            continue;
        }
        let commands = t["commands"].as_array().unwrap();
        let bin = commands.iter().filter_map(Value::as_str).find_map(|cmd| {
            env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .filter(|p| p.is_absolute())
                .map(|p| p.join(format!("{cmd}{}", env::consts::EXE_SUFFIX)))
                .find(|p| p.is_file())
                .map(|p| (cmd, p))
        });
        let mut path = root.clone();
        let mut contents = None;
        let file = t["file"].as_str().unwrap_or_default();
        if !file.is_empty()
            && file.split('/').all(|part| {
                path.push(part);
                part != ".." && !path.is_symlink()
            })
            && path
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() < 1048576)
        {
            contents = std::fs::read_to_string(&path).ok()
        }
        let text = contents.as_deref().unwrap_or_default();
        let configured = text.to_ascii_lowercase().contains("omniroute")
            || text.contains("localhost:20128")
            || text.contains("127.0.0.1:20128");
        if !batch {
            tools.push(json!({"id":id,"name":t["name"],"installed":bin.is_some(),"configured":configured,"configPath":if file.is_empty(){String::new()}else{path.to_string_lossy().into_owned()}}));
            continue;
        }
        let found = bin.is_some();
        let mut detection = json!({"installed":found||contents.is_some(),"runnable":found,"commandPath":bin.as_ref().map(|(_,p)|p)});
        if let Some(cmd) = bin
            .as_ref()
            .map(|(cmd, _)| *cmd)
            .or_else(|| commands.first().and_then(Value::as_str))
        {
            detection["command"] = cmd.into()
        }
        if !found {
            detection["reason"] = if contents.is_some() {
                "settings_found_binary_unresolved"
            } else {
                "not_found"
            }
            .into()
        }
        let endpoint = text
            .split(['"', '\'', ' ', '\n', '='])
            .filter_map(|s| reqwest::Url::parse(s).ok())
            .find(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
            .map(|u| u.origin().ascii_serialization());
        statuses[id] = json!({"detection":detection,"config":{"status":if !found{"not_installed"}else if configured{"configured"}else{"not_configured"},"endpoint":endpoint}});
        if let Some(value) = dates.get(id) {
            statuses[id]["lastConfiguredAt"] = value.clone()
        }
    }
    if batch {
        ok(statuses)
    } else if filter.is_empty() {
        ok(json!({"tools":tools}))
    } else if let Some(tool) = tools.pop() {
        ok(tool)
    } else {
        fail(400, format!("Unknown tool: {filter}"))
    }
}
fn sessions(db: &Connection, provider: &str) -> Result<Response> {
    let mut providers = BTreeSet::new();
    if provider.is_empty() {
        for r in rows(
            db,
            "SELECT DISTINCT provider FROM provider_connections WHERE is_active=1 AND provider LIKE '%-web'",
            [],
        )? {
            if let Some(p) = r["provider"].as_str() {
                providers.insert(p.to_owned());
            }
        }
    } else {
        providers.insert(provider.to_owned());
    }
    let mut results = vec![];
    for p in providers {
        let b=rows(db,"SELECT state,failure_count,last_failure_time FROM domain_circuit_breakers WHERE name=?",[&p])?.pop();
        let breaker=b.map(|r|json!({"state":r["state"],"inCooldown":false,"cooldownRemainingMs":null,"failureCount":r["failureCount"],"lastFailureAt":r["lastFailureTime"]}));
        let open = breaker.as_ref().is_some_and(|b| b["state"] == "OPEN");
        let mut row = json!({"provider":p,"pool":null,"breaker":breaker,"sessions":[],"health":if open{"down"}else{"healthy"},"issues":if open{vec!["Circuit breaker is open"]}else{vec![]}});
        if !provider.is_empty() {
            row["checkedAt"] = now().into();
            return ok(row);
        }
        results.push(row);
    }
    ok(json!({"checkedAt":now(),"providers":results}))
}
fn unpriced(db: &Connection) -> Result<Response> {
    let since = (chrono::Utc::now() - chrono::Duration::days(8))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut affected = BTreeSet::new();
    let mut models = vec![];
    let groups = rows(
        db,
        "SELECT lower(u.provider) provider,lower(u.model) model,count(*) requests,count(DISTINCT u.api_key_id) api_keys,max(u.timestamp) last_seen_at,group_concat(DISTINCT CASE WHEN k.usage_limit_enabled=1 AND (k.daily_usage_limit_usd>0 OR k.weekly_usage_limit_usd>0 OR k.five_hour_usage_limit_usd>0) THEN k.id END) limited FROM usage_history u LEFT JOIN api_keys k ON k.id=u.api_key_id WHERE u.timestamp>=? AND u.success=1 AND coalesce(u.provider_cost_usd,u.calculated_cost_usd) IS NULL GROUP BY lower(u.provider),lower(u.model) ORDER BY requests DESC,provider,model",
        [&since],
    )?;
    for mut row in groups {
        let (Some(provider), Some(model)) = (row["provider"].as_str(), row["model"].as_str())
        else {
            continue;
        };
        if billing::estimate(db, provider, model, 1, 0)?.is_some() {
            continue;
        }
        let keys = row
            .as_object_mut()
            .unwrap()
            .remove("limited")
            .unwrap_or_default();
        let ids = keys
            .as_str()
            .into_iter()
            .flat_map(|s| s.split(','))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        row["limitedApiKeys"] = json!(ids.len());
        affected.extend(ids);
        models.push(row);
    }
    models.sort_by_key(|m| std::cmp::Reverse(m["limitedApiKeys"].as_u64()));
    ok(
        json!({"policy":flags::unpriced(db)?,"sinceIso":since,"models":models,"limitedApiKeysAffected":affected.len()}),
    )
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "settings/authz-inventory" => inventory(db),
        "pricing/unpriced-usage" => unpriced(db),
        "cli-tools/detect" | "cli-tools/all-statuses" => cli_status(db, i),
        _ => sessions(db, i.param("provider")),
    }
}
