// Read the same persisted observations used by the dashboard. Never refresh an account on GET.
use super::*;
static PROVIDERS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/quota-providers.json"))
        .expect("quota providers")
});
pub(super) fn windows(db: &Connection, policy: &Value) -> Result<Value> {
    let mut windows = PROVIDERS["windows"].clone();
    for node in rows(
        db,
        "SELECT id,base_url FROM provider_nodes WHERE base_url IS NOT NULL",
        [],
    )? {
        let Ok(url) = reqwest::Url::parse(node["baseUrl"].as_str().unwrap().trim()) else {
            continue;
        };
        if matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url
                .host_str()
                .is_some_and(|s| s.trim_end_matches('.') == "token.sensenova.cn")
        {
            windows[node["id"].as_str().unwrap()] = json!(["5h", "7d"]);
        }
    }
    Ok(
        json!({"windows":windows,"defaults":{"globalThresholdPercent":policy["defaultThresholdPercent"],"providerWindowDefaults":policy["providerWindowDefaults"]}}),
    )
}
fn millis(s: &Value) -> Option<i64> {
    let raw = s.as_str()?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|d| d.timestamp_millis())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|d| d.and_utc().timestamp_millis())
        })
}
fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts)
        .unwrap()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub(crate) fn cached(db: &Connection, ts: i64) -> Result<BTreeMap<String, Value>> {
    let mut caches = dashboard::values(db, "providerLimitsCache")?;
    caches.retain(|_, v| millis(&v["fetchedAt"]).is_some());
    // Use the original observation time for each window even after another
    // window has advanced the connection's aggregate fetchedAt.
    let observed: BTreeMap<_, _> = caches
        .iter()
        .filter_map(|(id, c)| Some((id.clone(), millis(&c["fetchedAt"])?)))
        .collect();
    let snapshots=rows(db,"WITH windows AS (
      SELECT DISTINCT connection_id, window_key FROM quota_snapshots)
      SELECT s.connection_id,s.window_key,s.remaining_percentage,s.next_reset_at,s.created_at,s.raw_data
      FROM windows w JOIN provider_connections c ON c.id=w.connection_id
      JOIN quota_snapshots s ON s.id=(SELECT h.id FROM quota_snapshots h WHERE h.connection_id=w.connection_id
        AND h.provider=c.provider AND h.window_key=w.window_key ORDER BY h.created_at DESC,h.id DESC LIMIT 1)
      WHERE c.provider<>'codex'",[])?;
    for row in snapshots {
        let Some(at) = millis(&row["createdAt"]).filter(|v| *v <= ts) else {
            continue;
        };
        let raw: Value = row["rawData"]
            .as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        if raw["retired"] != true
            && raw["fractionReported"] != false
            && !row["remainingPercentage"].is_number()
        {
            continue;
        }
        let key = row["windowKey"].as_str().unwrap();
        let entry = caches
            .entry(row["connectionId"].as_str().unwrap().to_owned())
            .or_insert(json!({}));
        let prev = millis(&entry["quotas"][key]["observedAt"])
            .or_else(|| observed.get(row["connectionId"].as_str().unwrap()).copied());
        if prev.is_some_and(|t| t >= at) {
            continue;
        }
        if !entry["quotas"].is_object() {
            entry["quotas"] = json!({});
        }
        if raw["retired"] == true {
            if let Some(m) = entry["quotas"].as_object_mut() {
                m.remove(key);
            }
        } else {
            entry["quotas"][key] = json!({"remainingPercentage":row["remainingPercentage"],"resetAt":row["nextResetAt"],"observedAt":row["createdAt"],"fractionReported":raw["fractionReported"]!=false});
        }
        entry["fetchedAt"] = json!(iso(at.max(millis(&entry["fetchedAt"]).unwrap_or(0))));
        entry["source"] = json!("quota-snapshot");
    }
    Ok(caches)
}
pub(crate) fn remaining(w: &Value) -> Option<f64> {
    if w["unlimited"] == true || w["fractionReported"] == false {
        return None;
    }
    w["remainingPercentage"]
        .as_f64()
        .or_else(|| {
            let total = w["total"].as_f64().filter(|n| *n > 0.)?;
            Some((1. - w["used"].as_f64()? / total) * 100.)
        })
        .map(|n| n.clamp(0., 100.))
}
fn kind(name: &str, w: &Value) -> &'static str {
    let name = w["displayName"].as_str().unwrap_or(name).to_lowercase();
    let has = |tags: &[&str]| tags.iter().any(|s| name.contains(s));
    let short = w["windowSeconds"].as_i64().filter(|s| *s > 0).map_or_else(
        || {
            !has(&["week", "month", "7d", "overall"])
                && has(&["session", "5h", "five_hour", "five hour"])
        },
        |s| s <= 18000,
    );
    if short { "fiveHour" } else { "overall" }
}
fn scoped(provider: &str, key: &str, scope: &str) -> bool {
    match provider {
        "codex" => {
            key.contains("spark") == (scope == "spark")
                && (scope == "code_review" || !key.starts_with("code_review"))
        }
        "openrouter" => scope == ":free" || !matches!(key, "free_rpm" | "free_daily"),
        "antigravity" | "agy" => scope.is_empty() || key == scope,
        _ => true,
    }
}
fn decision(c: &Value, cache: &Value, policy: &Value, scope: &str, ts: i64) -> Value {
    let provider = c["provider"].as_str().unwrap();
    let psd = &c["providerSpecificData"];
    let local = &psd["limitPolicy"];
    let defaults = &policy["providerWindowDefaults"][provider];
    let overrides = &c["quotaWindowThresholds"];
    let global = policy["defaultThresholdPercent"].as_f64().unwrap_or(2.);
    let configured = |v: &Value| v.as_object().is_some_and(|m| !m.is_empty());
    let enabled = psd["quotaPreflightEnabled"] != false
        && (policy["enabled"] == true
            || global > 2.
            || psd["quotaPreflightEnabled"] == true
            || configured(overrides)
            || configured(defaults));
    let evaluate = !PROVIDERS["unavailable"]
        .as_array()
        .unwrap()
        .contains(&c["provider"]);
    let mut allowances = vec![];
    if provider == "claude" && psd["blockExtraUsage"] == false {
        allowances.push("extraUsage")
    }
    if provider == "codex" && psd["quotaPreflightEnabled"] == false && local["enabled"] == false {
        allowances.push("filteringDisabled")
    }
    let mut limits = json!({});
    let mut blockers = vec![];
    let mut exhausted = vec![];
    let mut available = false;
    for (key, w) in cache["quotas"].as_object().into_iter().flatten() {
        let threshold = if enabled {
            overrides[key]
                .as_f64()
                .or_else(|| defaults[key].as_f64())
                .unwrap_or(global)
        } else {
            0.
        };
        limits[key] = json!(threshold);
        if !scoped(provider, key, scope) || !allowances.is_empty() {
            continue;
        }
        let Some(left) = remaining(w) else { continue };
        if millis(&w["resetAt"]).is_some_and(|n| n <= ts) {
            continue;
        }
        let entry = |value: f64, cutoff: f64| json!({"name":key,"kind":kind(key,w),"resetAt":w["resetAt"],"remainingPercent":value,"cutoffPercent":cutoff});
        let applies = local["windows"]
            .as_array()
            .filter(|a| !a.is_empty())
            .map_or_else(
                || provider == "codex" && (key.contains("session") || key.contains("weekly")),
                |a| a.contains(&json!(key)),
            );
        let cutoff = 100.
            - local["thresholdPercent"]
                .as_f64()
                .unwrap_or(99.)
                .clamp(1., 100.);
        if local["enabled"].as_bool().unwrap_or(provider == "codex") && applies && left <= cutoff {
            blockers.push(entry(left, cutoff));
        } else if enabled
            && evaluate
            && left <= threshold + 1e-9
            && (provider != "codex" || applies)
        {
            blockers.push(entry((1. - (1. - left / 100.)) * 100., threshold));
        } else if left <= 0. {
            exhausted.push(entry(left, 0.))
        } else {
            available = true
        }
    }
    if !available && blockers.is_empty() {
        blockers = exhausted
    }
    if !blockers.is_empty() {
        allowances.clear()
    }
    let observed = millis(&cache["fetchedAt"]).map(iso);
    let usable = if !blockers.is_empty() {
        Some(false)
    } else {
        observed.as_ref().map(|_| true)
    };
    let mut d = json!({"usable":usable,"blockers":blockers,"allowanceReasons":allowances,"fetchedAt":observed,"displayCutoffs":limits});
    if enabled {
        d["cutoffEvaluated"] = json!(evaluate)
    }
    d
}
fn connection(c: &Value, cache: &Value, policy: &Value, ts: i64) -> Value {
    let provider = c["provider"].as_str().unwrap();
    let account = decision(c, cache, policy, "", ts);
    let mut scopes = vec![];
    let keys = cache["quotas"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut add = |id: &str, model: &str, windows: Vec<&str>| {
        if !windows.is_empty() {
            scopes.push(json!({"id":id,"kind":"scoped","model":model,"windows":windows,"decision":decision(c,cache,policy,id,ts)}))
        }
    };
    match provider {
        "codex" => {
            add(
                "spark",
                "gpt-5.3-codex-spark",
                keys.iter()
                    .copied()
                    .filter(|s| s.contains("spark"))
                    .collect(),
            );
            add(
                "code_review",
                "code_review",
                keys.iter()
                    .copied()
                    .filter(|s| s.starts_with("code_review"))
                    .collect(),
            );
        }
        "openrouter" => add(
            ":free",
            ":free",
            keys.iter()
                .copied()
                .filter(|s| matches!(*s, "free_daily" | "free_rpm"))
                .collect(),
        ),
        "claude" | "anthropic" => {
            for (id, m) in cache["modelQuotas"].as_object().into_iter().flatten() {
                if let Some(model) = m["claudeQuota"]["modelId"].as_str() {
                    add(id, model, vec![id])
                }
            }
        }
        "antigravity" | "agy" => {
            for key in &keys {
                add(key, key, vec![key])
            }
        }
        _ => {}
    }
    if !scopes.is_empty()
        && let Some((alias, group)) = catalog::SNAPSHOT["catalog"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, v)| v["id"] == provider)
        && let Some(raw) = group["models"][0]["id"].as_str()
    {
        let model = raw.strip_prefix(&format!("{alias}/")).unwrap_or(raw);
        let windows = keys
            .into_iter()
            .filter(|k| provider != "codex" || !k.contains("spark"))
            .collect::<Vec<_>>();
        scopes.insert(0,json!({"id":"account","kind":"scoped","model":model,"windows":windows,"decision":account}));
    }
    json!({"id":c["id"],"account":account,"scopes":scopes})
}
pub(super) async fn handle(State(app): State<App>, headers: HeaderMap, uri: Uri) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    app.store.run(move |db|{
        let tx=db.unchecked_transaction()?;
        let policy=&resilience::resolved(&tx,None)?["quotaPreflight"];
        if uri.path().ends_with("quota-windows"){return Ok(ok(windows(&tx,policy)?))}
        let ts=Utc::now().timestamp_millis();
        let caches=cached(&tx,ts)?;
        let connections=rows(&tx,"SELECT id,provider,provider_specific_data,quota_window_thresholds_json FROM provider_connections ORDER BY priority ASC,updated_at DESC",[])?
            .iter().map(|c|connection(c,caches.get(c["id"].as_str().unwrap()).unwrap_or(&Value::Null),policy,ts)).collect::<Vec<_>>();
        Ok(([("cache-control","no-store")],Json(json!({"generatedAt":iso(ts),"connections":connections}))).into_response())
    }).await.unwrap_or_else(internal)
}
