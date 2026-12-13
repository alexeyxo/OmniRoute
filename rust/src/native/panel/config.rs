use super::*;
fn chaos(db: &Connection, i: &Input) -> Result<Response> {
    let fallback = json!({"enabled":false,"defaultMode":"parallel","providerOverrides":[],"timeoutMs":120000,"maxTokens":4096});
    let mut v = getv(db, "settings", "chaosModeConfig")?;
    if v.is_null() || i.m != Method::GET {
        v = fallback
    }
    if i.m == Method::GET {
        return ok(json!({"config":v}));
    }
    if i.m == Method::PUT {
        if !i.v.is_object() {
            return fail(400, "Invalid request");
        }
        for key in [
            "enabled",
            "defaultMode",
            "providerOverrides",
            "systemPrompt",
            "timeoutMs",
            "maxTokens",
        ] {
            if let Some(x) = i.v.get(key) {
                v[key] = x.clone()
            }
        }
        if !v["enabled"].is_boolean()
            || !matches!(
                v["defaultMode"].as_str(),
                Some("parallel" | "collaborative")
            )
            || !(5000..=600000).contains(&v["timeoutMs"].as_i64().unwrap_or(0))
            || !(256..=128000).contains(&v["maxTokens"].as_i64().unwrap_or(0))
            || v.get("systemPrompt")
                .is_some_and(|s| s.as_str().is_none_or(|v| v.len() > 10000))
        {
            return fail(400, "Invalid request");
        }
        let Some(list) = v["providerOverrides"]
            .as_array_mut()
            .filter(|a| a.len() <= 200)
        else {
            return fail(400, "Invalid request");
        };
        for item in list {
            if !item["providerId"].as_str().is_some_and(|s| !s.is_empty())
                || item.get("modelId").is_some_and(|m| !m.is_string())
                || item.get("enabled").is_some_and(|e| !e.is_boolean())
            {
                return fail(400, "Invalid request");
            }
            if item.get("enabled").is_none() {
                item["enabled"] = true.into()
            }
        }
    }
    put(db, "settings", "chaosModeConfig", &v)?;
    ok(
        json!({"config":v,"message":if i.m==Method::DELETE{"Chaos config reset to defaults"}else{"Chaos config updated"}}),
    )
}
fn versions(db: &Connection, i: &Input) -> Result<Response> {
    let mut map = getv(db, "settings", "cliVersionOverrides")?;
    if !map.is_object() {
        map = json!({})
    }
    let mut items = vec![];
    for (key, pinned, var) in [
        ("claude", "2.1.280", "CLAUDE_CODE_VERSION"),
        ("codex", "0.165.0", "CODEX_CLIENT_VERSION"),
    ] {
        let valid = |s: &str| {
            s.len() <= 32
                && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
                && s.bytes()
                    .all(|x| x.is_ascii_alphanumeric() || b".-_".contains(&x))
        };
        if i.m == Method::PUT
            && let Some(v) = i.v.get(key)
        {
            if v.is_null() || v == "" {
                map.as_object_mut().unwrap().remove(key);
            } else if valid(i.text(key)) {
                map[key] = i.text(key).into()
            } else {
                return fail(400, "Invalid version");
            }
        }
        let env = env::var(var).ok().filter(|s| valid(s));
        let source = if map[key].is_string() {
            "settings"
        } else if env.is_some() {
            "env"
        } else {
            "default"
        };
        let effective = map[key].as_str().or(env.as_deref()).unwrap_or(pinned);
        items.push(json!({"key":key,"version":map[key],"effective":effective,"source":source,"pinned":pinned}));
    }
    if i.m == Method::PUT {
        put(db, "settings", "cliVersionOverrides", &map)?
    }
    ok(json!({"items":items}))
}
fn quota(db: &Connection, i: &Input) -> Result<Response> {
    let mut cfg = getv(db, "settings", "quotaStore")?;
    if i.m == Method::PUT {
        let driver = i.text("driver");
        let url = i.text("redisUrl");
        if !matches!(driver, "sqlite" | "redis") {
            return fail(400, "Invalid quota store driver");
        }
        if driver == "redis" && url.is_empty() {
            return Ok(bad("Redis URL is required when driver is set to 'redis'"));
        }
        cfg = json!({"driver":driver});
        if !url.is_empty() {
            if !url::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "redis" | "rediss")) {
                return fail(400, "Invalid Redis URL");
            }
            let crypt = i.app.shared.as_ref().unwrap();
            put(db, "native_quota", "redis", &json!(crypt.encode(url)?))?;
            cfg["redisUrlConfigured"] = true.into();
        } else {
            put(db, "native_quota", "redis", &Value::Null)?
        }
        put(db, "settings", "quotaStore", &cfg)?;
    }
    let driver = cfg["driver"]
        .as_str()
        .map(String::from)
        .or_else(|| env::var("QUOTA_STORE_DRIVER").ok())
        .unwrap_or("sqlite".into());
    let set = cfg["redisUrlConfigured"] == true
        || cfg["redisUrl"].as_str().is_some_and(|s| !s.is_empty())
        || (i.m == Method::GET && env::var("QUOTA_STORE_REDIS_URL").is_ok_and(|s| !s.is_empty()));
    ok(json!({"driver":driver,"redisUrlConfigured":set,"redisUrl":null}))
}
fn compile(p: &Value) -> Option<regex::Regex> {
    let pat = p["pattern"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512)?;
    let flags = p["flags"].as_str().unwrap_or_default();
    if !flags.chars().all(|c| "gimsu".contains(c)) {
        return None;
    }
    let source = match p["type"].as_str().unwrap_or("regex") {
        "wildcard" => regex::escape(pat).replace(r"\*", ".*?").replace(r"\?", "."),
        "regex" => pat.to_string(),
        _ => return None,
    };
    regex::RegexBuilder::new(&source)
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        .size_limit(1_000_000)
        .build()
        .ok()
}
fn pii(db: &Connection, i: &Input) -> Result<Response> {
    if i.m == Method::POST {
        let Some(re) = compile(&i.v) else {
            return Ok(management::denied(
                StatusCode::BAD_REQUEST,
                "Pattern rejected",
            ));
        };
        let Some(text) = i.v["sampleText"].as_str().filter(|t| t.len() <= 16384) else {
            return fail(400, "Invalid sampleText");
        };
        let all = re.find_iter(text).map(|m| m.as_str()).collect::<Vec<_>>();
        return ok(
            json!({"valid":true,"matches":&all[..all.len().min(50)],"count":all.len(),"preview":re.replace_all(text,"[CUSTOM_REDACTED]")}),
        );
    }
    if i.m == Method::PUT {
        if let Some(v) = i.v.get("enabledTypes") {
            if !v.is_null()
                && !v.as_array().is_some_and(|a| {
                    a.iter()
                        .all(|x| CATALOG["pii"].as_array().unwrap().contains(x))
                })
            {
                return fail(400, "Invalid type");
            }
            put(db, "pii_settings", "enabledTypes", v)?;
        }
        if let Some(v) = i.v.get("customPatterns") {
            let mut ids = BTreeSet::new();
            if !v.as_array().is_some_and(|a| {
                a.len() <= 50
                    && a.iter().all(|p| {
                        compile(p).is_some()
                            && p["id"].is_string()
                            && ids.insert(p["id"].to_string())
                    })
            }) {
                return fail(400, "Invalid custom patterns");
            }
            put(db, "pii_settings", "customPatterns", v)?;
        }
        if i.v.get("customPatterns").is_none() && i.v.get("enabledTypes").is_none() {
            return fail(400, "Nothing to update");
        }
    }
    let custom = getv(db, "pii_settings", "customPatterns")?;
    ok(
        json!({"requestMaskingEnabled":flags::enabled(db,"PII_REDACTION_ENABLED",false)?,"responseSanitizationEnabled":flags::enabled(db,"PII_RESPONSE_SANITIZATION",false)?,"availableTypes":CATALOG["pii"],"enabledTypes":getv(db,"pii_settings","enabledTypes")?,"customPatterns":custom.as_array().cloned().unwrap_or_default(),"stats":{"since":now(),"total":0,"request":{},"response":{}}}),
    )
}
fn free(db: &Connection, i: &Input) -> Result<Response> {
    let all = CATALOG["free"].as_array().unwrap();
    let configured: BTreeSet<String> = db
        .prepare("SELECT DISTINCT provider FROM provider_connections")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if i.m == Method::GET {
        return ok(
            json!({"providers":all.iter().filter(|v|!configured.contains(v["id"].as_str().unwrap_or(""))).collect::<Vec<_>>()}),
        );
    }
    if i.v["confirmed"] != true {
        return Ok(validation::invalid(vec![
            json!({"field":"confirmed","message":"Invalid input: expected true"}),
        ]));
    }
    let Some(ids) = i.v["providerIds"]
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= 20)
    else {
        return fail(400, "Invalid request");
    };
    let mut out = vec![];
    let mut seen = BTreeSet::new();
    for id in ids {
        let Some(id) = id.as_str().map(str::trim) else {
            return fail(400, "Invalid request");
        };
        if !seen.insert(id) {
            continue;
        }
        let Some(p) = all.iter().find(|p| p["id"] == id) else {
            return fail(400, "One or more providers are not eligible");
        };
        if configured.contains(id) {
            out.push(json!({"providerId":id,"status":"skipped","reason":"already-configured"}));
            continue;
        }
        let uid = uuid::Uuid::new_v4().to_string();
        db.execute("INSERT INTO provider_connections(id,provider,name,auth_type,is_active,test_status,default_model,created_at,updated_at) VALUES(?,?,?,'no-auth',1,'unknown',?,?,?)",params![uid,id,p["name"].as_str(),p["defaultModel"].as_str(),now(),now()])?;
        out.push(json!({"providerId":id,"status":"created","connectionId":uid}));
    }
    ok(json!({"results":out}))
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "chaos/config" => chaos(db, i),
        "settings/cli-versions" => versions(db, i),
        "settings/quota-store" => quota(db, i),
        "settings/pii" | "settings/pii/test" => pii(db, i),
        "providers/web-session-contract" => ok(CATALOG["web"].clone()),
        "providers/free-onboarding" => free(db, i),
        "guardrails" => ok(json!({"guardrails":CATALOG["guardrails"]})),
        "plugins/marketplace" => ok(json!({"plugins":CATALOG["marketplace"]})),
        _ => unreachable!(),
    }
}
