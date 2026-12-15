use super::*;
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "settings/obsidian/webdav" => vault(db, i),
        "providers/codex-cooldown" => cooldown(db, i),
        path if path.ends_with("/chatgpt-web-codex-doctor") => doctor(db, i),
        "modality-bridge/video/runtime" | "modality-bridge/stats" => bridge(db, i),
        path if path.starts_with("plugins/") => {
            let name = i.param("name");
            let on = path.ends_with("/activate");
            let n=db.execute("UPDATE plugins SET enabled=?1,status=?2,updated_at=?3,activated_at=CASE WHEN ?1 THEN ?3 ELSE activated_at END,error_message=NULL WHERE name=?4",params![on,if on{"active"}else{"inactive"},now(),name])?;
            if on && n == 0 {
                return status(
                    400,
                    json!({"error":{"message":"Failed to activate plugin","type":"invalid_request_error","code":"bad_request"}}),
                );
            }
            ok(
                json!({"success":true,"message":format!("Plugin '{name}' {}activated",if on{""}else{"de"})}),
            )
        }
        _ => explain(
            db,
            if i.id().is_empty() {
                i.param("requestId")
            } else {
                i.id()
            },
        ),
    }
}
fn cooldown(db: &Connection, i: &Input) -> Result<Response> {
    let id = i.text("connectionId");
    if id.is_empty() || id.len() > 256 || i.v.as_object().is_none_or(|v| v.len() != 1) {
        return fail(400, "Invalid connectionId.");
    }
    let Some(mut row) = rows(
        db,
        "SELECT provider_specific_data FROM provider_connections WHERE id=? AND provider='codex'",
        [id],
    )?
    .pop() else {
        return fail(404, "Codex account not found.");
    };
    let v = &mut row["providerSpecificData"];
    if !v.is_object() {
        *v = json!({})
    }
    for k in [
        "codexScopeRateLimitedUntil",
        "codexScopeRateLimitSource",
        "codexExhaustedWindowByScope",
    ] {
        if let Some(m) = v[k].as_object_mut() {
            m.remove("codex");
        } else {
            v[k] = json!({})
        }
    }
    if v["codexQuotaState"]["scope"] == "codex" {
        v.as_object_mut().unwrap().remove("codexExhaustedWindow");
    }
    db.execute(
        "UPDATE provider_connections SET provider_specific_data=?,updated_at=? WHERE id=?",
        params![v.to_string(), now(), id],
    )?;
    ok(json!({"ok":true}))
}
fn vault(db: &Connection, i: &Input) -> Result<Response> {
    let ns = "obsidian";
    let secret = i.app.shared.as_ref().unwrap();
    if i.m == Method::GET {
        let enabled = getv(db, ns, "webdav_enabled")? == true;
        let mut username = Value::Null;
        let mut password = Value::Null;
        if enabled {
            username = getv(db, ns, "webdav_username")?;
            if let Some(s) = getv(db, ns, "webdav_password")?.as_str() {
                password = json!(secret.decode(s.into())?)
            }
        }
        return ok(
            json!({"webdavEnabled":enabled,"webdavUsername":username,"webdavPasswordSet":!password.is_null(),"webdavPassword":password,"vaultPath":getv(db,ns,"vault_path")?}),
        );
    }
    if i.m == Method::DELETE {
        for key in [
            "webdav_enabled",
            "webdav_username",
            "webdav_password",
            "vault_path",
        ] {
            put(db, ns, key, &Value::Null)?
        }
        return ok(json!({"success":true}));
    }
    let path = i.text("vaultPath");
    let invalid = |s: &str| {
        status(
            400,
            json!({"error":{"message":s,"type":"invalid_request_error","code":"bad_request"}}),
        )
    };
    if path.is_empty() || path.len() > 4096 || i.v.as_object().is_none_or(|o| o.len() != 1) {
        return invalid("Missing or invalid vaultPath");
    }
    let Ok(dir) = std::fs::canonicalize(path) else {
        return invalid(&format!("Vault directory not found: {path}"));
    };
    if !dir.is_dir() {
        return invalid(&format!("Path is not a directory: {path}"));
    }
    let data = i.app.server.as_ref().unwrap().data.canonicalize()?;
    let home = std::fs::canonicalize(env::var("HOME")?)?;
    if dir.starts_with(&data)
        || data.starts_with(&dir)
        || home.starts_with(&dir)
        || dir.components().count() < 3
        || [
            "/etc",
            "/private/etc",
            "/var",
            "/usr",
            "/bin",
            "/System",
            "/Library",
            "/proc",
            "/sys",
            "/dev",
            "/boot",
        ]
        .iter()
        .any(|p| dir.starts_with(p))
    {
        return invalid("Invalid vault directory");
    }
    use rand::distr::SampleString;
    let user = rand::distr::Alphanumeric.sample_string(&mut rand::rng(), 12);
    let password = rand::distr::Alphanumeric.sample_string(&mut rand::rng(), 24);
    for (k, v) in [
        ("vault_path", json!(dir)),
        ("webdav_username", json!(user)),
        ("webdav_password", json!(secret.encode(&password)?)),
        ("webdav_enabled", json!(true)),
    ] {
        put(db, ns, k, &v)?
    }
    ok(json!({"username":user,"password":password,"vaultPath":dir}))
}
fn bridge(db: &Connection, i: &Input) -> Result<Response> {
    let mut v = if i.path().ends_with("/runtime") {
        let version = |cmd: &str| -> Option<String> {
            let r = std::process::Command::new(cmd)
                .arg("-version")
                .output()
                .ok()?;
            if !r.status.success() {
                return None;
            }
            Some(
                String::from_utf8_lossy(&r.stdout)
                    .split_whitespace()
                    .nth(2)?
                    .to_owned(),
            )
        };
        let a = version("ffmpeg");
        let b = version("ffprobe");
        let mut v =
            json!({"available":a.is_some()&&b.is_some(),"ffmpegVersion":a,"ffprobeVersion":b});
        if v["available"] == false {
            v["reason"] = json!("ffmpeg and ffprobe are required")
        }
        v
    } else {
        let settings = dashboard::values(db, "settings")?;
        let model = ["videoBridgeModel", "visionBridgeModel"]
            .iter()
            .find_map(|k| settings.get(*k)?.as_str().filter(|s| !s.trim().is_empty()))
            .unwrap_or("openai/gpt-4o-mini");
        let mut out = json!({});
        for k in ["audio", "vision", "video"] {
            let mut counters = json!({"attempts":0,"averageLatencyMs":0,"bridged":0,"cacheHits":0,"resultCacheBytes":0,"resultCacheHits":0,"resultCacheLatencyMs":0,"resultSingleflightCoalesced":0,"failures":0,"fusionRuns":0,"fusionPartials":0,"lastUsedAt":null,"latencySamples":0,"successes":0,"totalLatencyMs":0});
            if let Some(m) = getv(db, "modality_bridge_stats", k)?.as_object() {
                for (key, value) in m {
                    if counters.get(key).is_some() {
                        counters[key] = value.clone()
                    }
                }
            }
            out[k] = counters
        }
        let (bytes, entries) = i.app.server.as_ref().unwrap().video.usage();
        out["video"]["drilldown"] = json!({"enabled":settings.get("modalityBridgeVideoDrilldownEnabled").or_else(||settings.get("videoBridgeDrilldownEnabled"))==Some(&Value::Bool(true)),"remoteEnabled":crate::native::video::remote_enabled(&settings),"retainedBytes":bytes,"retainedEntries":entries});
        out["video"]["promotion"] = json!({"model":model,"segmentAware":"hold","contactSheet":"hold","contextVerified":false});
        out
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(v.take())).into_response())
}
fn explain(db: &Connection, id: &str) -> Result<Response> {
    let Some(r) = rows(db, "SELECT * FROM call_logs WHERE id=?", [id])?.pop() else {
        return fail(404, "Routing decision not found");
    };
    let combo = r["comboName"].as_str().filter(|s| !s.is_empty());
    let provider = r["provider"].as_str().unwrap_or("unknown");
    let model = r["model"].as_str().unwrap_or("unknown");
    let target = format!("{provider}/{model}");
    let via = combo.map_or_else(|| "directly".to_owned(), |s| format!("through combo {s}"));
    let stats=rows(db,"SELECT count(*) sample_size,round(avg(status>=200 AND status<400)*100) success_rate,round(avg(duration)) avg_latency_ms,max(timestamp) last_used_at,CASE WHEN status>=200 AND status<400 THEN 'ok' ELSE 'error' END last_status FROM (SELECT status,duration,timestamp FROM call_logs WHERE provider IS ? AND model IS ? ORDER BY timestamp DESC LIMIT 100)",params![r["provider"].as_str(),r["model"].as_str()])?.pop().unwrap();
    let ms = r["duration"].as_f64().unwrap_or_default();
    let passed = (200..400).contains(&r["status"].as_i64().unwrap_or_default());
    let score = ((if passed { 0.4 } else { 0.0 })
        + (if ms > 0. {
            0.25 - ms.min(15000.) / 60000.
        } else {
            0.1
        })
        + stats["successRate"].as_f64().unwrap_or(40.) / 400.
        + if r["cacheSource"] == "semantic" {
            0.1
        } else {
            0.05
        })
        * 1000.;
    let mut req = json!({});
    for k in [
        "id",
        "timestamp",
        "method",
        "path",
        "requestedModel",
        "requestType",
        "sourceFormat",
        "targetFormat",
        "cacheSource",
        "apiKeyName",
    ] {
        req[k] = r[k].clone()
    }
    let selected = json!({"provider":provider,"model":model,"account":r["account"],"connectionId":r["connectionId"],"comboStepId":r["comboStepId"],"comboExecutionKey":r["comboExecutionKey"],"durationMs":ms,"status":r["status"],"tokensIn":r["tokensIn"],"tokensOut":r["tokensOut"]});
    let mut out = json!({"comboUsed":combo,"providerSelected":r["provider"],"modelUsed":r["model"],"score":score.round()/1000.,"costActual":0,"latencyActual":ms});
    let mut decision = out.clone();
    decision["status"] = r["status"].clone();
    decision["factors"] = json!([{"name":"Target reliability","value":stats["successRate"],"status":if passed{"positive"}else{"negative"},"weight":0.25,"details":target}]);
    let fallbacks = rows(
        db,
        "SELECT id,model,provider,status,duration duration_ms FROM call_logs WHERE id!=? AND combo_execution_key=? AND status>=400 AND timestamp<=? ORDER BY timestamp DESC LIMIT 20",
        params![id, r["comboExecutionKey"].as_str(), r["timestamp"].as_str()],
    )?;
    decision["fallbacksTriggered"] = json!(fallbacks);
    out.as_object_mut().unwrap().extend(json!({"requestId":id,"generatedAt":now(),"routeType":if combo.is_some(){"combo"}else{"direct"},"confidence":if r["hasPipelineDetails"]==1{"high"}else if combo.is_some(){"medium"}else{"low"},"summary":format!("Request {id} was routed {via} to {target}."),"decision":decision,"request":req,"selectedTarget":selected,"targetStats":stats,"fallbacksTriggered":fallbacks,"relatedTargets":fallbacks,"evidence":[target],"recommendations":[],"limitations":["Recent local call logs only"],"decisionReplay":null,"resilience":null,"reasoningRouting":null}).as_object().unwrap().clone());
    ok(out)
}

// Read only the verification marker in OmniRoute's runtime directory. No browser
// profile, cookies or credentials are opened, and GET never starts a process.
fn doctor(db: &Connection, i: &Input) -> Result<Response> {
    use std::path::{Path, PathBuf};
    let Some(row)=rows(db,"SELECT provider_specific_data,length(api_key)>0 configured,length(last_error)>0 has_error FROM provider_connections WHERE id=? AND provider='chatgpt-web-codex'",[i.id()])?.pop()else{return fail(404,"ChatGPT Web (Codex) connection not found")};
    let data = &row["providerSpecificData"];
    let root = env::var_os("CODEX_CHATGPT_WEB_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            i.app
                .server
                .as_ref()
                .unwrap()
                .data
                .join("chatgpt-web-codex")
        });
    let dir = root
        .join("connections")
        .join(&keys::secret::fingerprint(i.id())[..32]);
    let runtime = root.join("tunnel-client");
    let metadata = |path: PathBuf| -> Value {
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 65536)
        {
            return Value::Null;
        }
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    };
    let stored = dir.join("storage-state.json").is_file();
    let marker = metadata(dir.join("storage-state.json.verified.json"));
    let login = stored
        && marker["version"] == 1
        && marker["authenticated"] == true
        && marker["pendingBrowserVerification"] != true
        && marker["verifiedAt"].is_string();
    let cdp = env::var("CHATGPT_WEB_CODEX_CDP_URL").is_ok_and(|s| !s.trim().is_empty());
    let chrome = ["CHATGPT_WEB_CODEX_CHROME_PATH", "CHROME_PATH"]
        .iter()
        .filter_map(env::var_os)
        .any(|p| Path::new(&p).is_file())
        || [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ]
        .iter()
        .any(|p| Path::new(p).is_file())
        || ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
            .iter()
            .filter_map(env::var_os)
            .any(|base| {
                Path::new(&base)
                    .join("Google/Chrome/Application/chrome.exe")
                    .is_file()
            });
    let binary = runtime
        .join(if cfg!(windows) {
            "tunnel-client.exe"
        } else {
            "tunnel-client"
        })
        .is_file();
    let owner = metadata(runtime.join("supervisor-lease.json"))["pid"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0 && *n < i32::MAX as u32);
    let running = owner.is_some_and(|pid| crate::stdio::alive(pid as i32));
    let owned = owner == Some(std::process::id());
    let mut lease = json!({"ownedByCurrentProcess":owned,"conflict":running&&!owned});
    if let Some(pid) = owner {
        lease["ownerPid"] = json!(pid)
    }
    let capability = |key: &str, default: bool| {
        marker[key]
            .as_bool()
            .filter(|_| login)
            .or_else(|| data[key].as_bool())
            .unwrap_or(default)
    };
    ok(json!({"status":{
    "browser":{"ready":cdp||chrome,"mode":if cdp{"internal-cdp"}else if chrome{"local-chromium"}else{"unavailable"}},
    "storageState":{"ready":stored&&row["configured"]==1},"login":{"ready":login},"temporaryChats":{"ready":login},
    "tunnelBinary":{"ready":binary},"tunnel":{"ready":false,"processRunning":running,"healthy":false,"detail":"not checked"},
    "connector":{"ready":data["connectorName"].as_str().is_some_and(|s|!s.trim().is_empty())},
    "toolRoundtrip":{"ready":false},"runtime":{"activeTurns":0,"waitingTurns":0,"browserWorkers":0,"brokers":0},
    "lease":lease,"solAvailable":capability("solAvailable",true),"proAvailable":capability("proAvailable",false),
    "recovery":{"interactiveLoginRequired":stored&&!login},"lastError":(row["hasError"]==1).then_some("Provider error")
    }}))
}
