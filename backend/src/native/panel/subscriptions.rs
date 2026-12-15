use super::*;
fn redact(s: &str) -> Result<String> {
    let mut u = reqwest::Url::parse(s)?;
    ensure!(
        matches!(u.scheme(), "https" | "http"),
        "Invalid subscription URL"
    );
    if u.username().is_empty() && u.password().is_none() {
        return Ok(s.to_owned());
    }
    let _ = u.set_username("");
    let _ = u.set_password(None);
    Ok(u.into())
}
fn view(mut v: Value) -> Result<Value> {
    v["url"] = redact(v["url"].as_str().unwrap_or_default())?.into();
    let mirrors = serde_json::from_str::<Vec<String>>(v["mirrorUrls"].as_str().unwrap_or("[]"))
        .unwrap_or_default();
    v["mirrorUrls"] = json!(
        mirrors
            .iter()
            .filter_map(|s| redact(s).ok())
            .collect::<Vec<_>>()
    );
    for k in ["ruleProviders", "lastNodes", "selectorLastSwitchBySelector"] {
        v[k] = serde_json::from_str(v[k].as_str().unwrap_or("null")).unwrap_or_default()
    }
    for k in [
        "controlUrl",
        "coreConfigPath",
        "localCoreEndpoint",
        "selectorLastSwitchAt",
        "selectorLastSwitchResult",
        "selectorLastSwitchMember",
        "selectorLastSwitchKind",
        "lastFetchedAt",
        "error",
        "lastErrorAt",
    ] {
        if v.get(k).is_none() {
            v[k] = Value::Null
        }
    }
    v["hasControlSecret"] = v["controlSecretEnc"].is_string().into();
    v["coreReloadMode"] = if v["coreConfigPath"].is_string() {
        "file"
    } else {
        "undeclared"
    }
    .into();
    v.as_object_mut().unwrap().remove("controlSecretEnc");
    v.as_object_mut().unwrap().remove("coreBinaryPath");
    Ok(v)
}
fn one(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(rows(db, "SELECT * FROM proxy_subscriptions WHERE id=?", [id])?.pop())
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    if i.m == Method::GET && i.id().is_empty() {
        let items = rows(
            db,
            "SELECT * FROM proxy_subscriptions ORDER BY created_at DESC",
            [],
        )?
        .into_iter()
        .map(view)
        .collect::<Result<Vec<_>>>()?;
        return ok(json!({"items":items}));
    }
    let mut v = if i.m == Method::POST {
        json!({"id":uuid::Uuid::new_v4().to_string(),"mode":"global","enabled":false,"updateIntervalMinutes":60,"selectorMinGapSeconds":60})
    } else if let Some(row) = one(db, i.id())? {
        row
    } else {
        return fail(404, "Subscription not found");
    };
    if i.m == Method::DELETE {
        db.execute("DELETE FROM proxy_assignments WHERE proxy_id IN (SELECT id FROM proxy_registry WHERE subscription_id=?)",[i.id()])?;
        db.execute(
            "DELETE FROM proxy_registry WHERE subscription_id=?",
            [i.id()],
        )?;
        db.execute("DELETE FROM proxy_subscriptions WHERE id=?", [i.id()])?;
        return ok(json!({"deleted":true}));
    }
    if i.m == Method::GET {
        let v = view(v)?;
        if i.path().ends_with("/nodes") {
            return ok(
                json!({"id":v["id"],"name":v["name"],"mode":v["mode"],"enabled":v["enabled"],"status":v["status"],"error":v["error"],"lastFetchedAt":v["lastFetchedAt"],"nodes":v["lastNodes"].as_array().cloned().unwrap_or_default()}),
            );
        }
        return ok(v);
    }
    for k in [
        "name",
        "url",
        "enabled",
        "mode",
        "localCoreEndpoint",
        "updateIntervalMinutes",
        "selectorMinGapSeconds",
    ] {
        if let Some(x) = i.v.get(k) {
            v[k] = x.clone()
        }
    }
    for k in ["ruleProviders", "mirrorUrls"] {
        if let Some(list) = i.v.get(k) {
            if !list.is_null()
                && !list
                    .as_array()
                    .is_some_and(|a| a.iter().all(Value::is_string))
            {
                return fail(400, "Invalid list");
            }
            v[k] = list.to_string().into()
        }
    }
    let id = v["id"].as_str().unwrap();
    let name = v["name"].as_str().unwrap_or_default().trim();
    let url = v["url"].as_str().unwrap_or_default().trim();
    if name.is_empty() {
        return fail(400, "name is required");
    }
    if url.is_empty() {
        return fail(400, "url is required");
    }
    if redact(url).is_err() {
        return fail(400, "Invalid subscription URL");
    }
    if !v["enabled"].is_boolean() || !matches!(v["mode"].as_str(), Some("global" | "rule")) {
        return fail(400, "Invalid subscription");
    }
    let t = now();
    db.execute("INSERT INTO proxy_subscriptions(id,name,url,enabled,mode,rule_providers,mirror_urls,local_core_endpoint,update_interval_minutes,selector_min_gap_seconds,created_at,updated_at)
 VALUES(?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,url=excluded.url,enabled=excluded.enabled,mode=excluded.mode,rule_providers=excluded.rule_providers,mirror_urls=excluded.mirror_urls,local_core_endpoint=excluded.local_core_endpoint,update_interval_minutes=excluded.update_interval_minutes,selector_min_gap_seconds=excluded.selector_min_gap_seconds,updated_at=excluded.updated_at",
 params![id,name,url,v["enabled"].as_bool(),v["mode"].as_str(),v["ruleProviders"].as_str(),v["mirrorUrls"].as_str(),v["localCoreEndpoint"].as_str(),v["updateIntervalMinutes"].as_i64().unwrap_or(60).clamp(1,10080),v["selectorMinGapSeconds"].as_i64().unwrap_or(60).clamp(1,86400),t,t])?;
    status(
        if i.m == Method::POST { 201 } else { 200 },
        view(one(db, id)?.unwrap())?,
    )
}
