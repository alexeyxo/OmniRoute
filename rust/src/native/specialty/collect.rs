//! Skill discovery and opt-in multi-provider runs.
use super::*;
use axum::body::Body;
use futures_util::{StreamExt, stream};
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/github-skills", get(search).post(plan))
        .route("/api/skills/collect/install", post(plan))
        .route("/api/skills/collect/detect", get(search))
        .route("/api/skills/skillssh/install", post(install))
        .route("/api/chaos/run", post(chaos))
        .route("/api/skills/collect/chaos", post(chaos))
}
fn denied() -> Response {
    management::denied(StatusCode::UNAUTHORIZED, "Authentication required")
}
fn segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}
fn category(text: &str) -> &'static str {
    [
        (
            "security",
            "security pentest exploit malware forensics vulnerability",
        ),
        ("data-science", "data analytics pandas ml model train"),
        ("devops", "deploy docker k8s terraform ci/cd pipeline"),
        ("creative", "design image video art music"),
        ("productivity", "email doc slide report calendar"),
        ("research", "paper arxiv academic literature"),
        (
            "software-development",
            "code refactor test lint review debug",
        ),
        ("media", "youtube transcript gif video audio"),
    ]
    .into_iter()
    .find_map(|(name, keywords)| {
        keywords
            .split_whitespace()
            .any(|word| text.contains(word))
            .then_some(name)
    })
    .unwrap_or("imported-github")
}
const TOOLS: &str = "claude codex hermes opencode gemini cursor copilot cline windsurf devin antigravity kilocode openclaw droid continue qwen";
async fn plan(State(app): State<App>, h: HeaderMap, uri: Uri, Json(v): Json<Value>) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let collect = uri.path().ends_with("/install");
    let repo = string(&v["repoName"]);
    let skill = repo.rsplit('/').next().unwrap_or_default();
    if !repo.split('/').all(segment) {
        return plain(400, "repoName is required");
    }
    let targets = if !collect && v.get("targets").is_none() {
        vec![json!("hermes")]
    } else {
        arr(&v["targets"]).to_vec()
    };
    if collect && !(1..=10).contains(&targets.len()) {
        return plain(400, "at least one target required");
    }
    let home = env::var("HOME")
        .or_else(|_| env::var("USERPROFILE"))
        .unwrap_or_default();
    let cat = category(&format!("{skill} {}", string(&v["description"])).to_lowercase());
    let mut results = vec![];
    for t in targets {
        let target = string(&t);
        if !(if collect {
            TOOLS.split_whitespace().any(|s| s == target)
        } else {
            matches!(target, "hermes" | "claude" | "gemini" | "opencode")
        }) {
            let error = if collect {
                format!(
                    "Unknown target tool: \"{target}\". Supported: {}",
                    TOOLS.replace(' ', ", ")
                )
            } else {
                format!("Unknown install target: {target}")
            };
            results.push(json!({"target":target,"ok":false,"action":"error","error":error}));
            continue;
        }
        let root = if target == "hermes" {
            "AppData/Local/hermes".to_owned()
        } else {
            format!(".{target}")
        };
        let dir = format!("{home}/{root}/skills/{cat}");
        let mut item = json!({"target":target,"ok":true,"action":"planned","destDir":dir});
        if collect {
            let dest = format!("{dir}/{skill}");
            item["destDir"] = json!(dest);
            item["note"] = json!(format!(
                "Ready: SKILL.md from {repo} can be synced to {dest}"
            ))
        }
        results.push(item)
    }
    let ok = results.iter().all(|v| v["ok"] == true);
    let mut reply = json!({"repoName":repo,"skillName":skill,"results":results});
    reply[if collect { "ok" } else { "allOk" }] = json!(ok);
    Json(reply).into_response()
}
fn tool_match(id: &str, text: &str) -> bool {
    let aliases: &[&str] = match id {
        "claude" => &["anthropic"],
        "codex" => &["openai", "gpt"],
        "hermes" => &["nous-research"],
        "hermes-agent" => &["hermes"],
        "whycodes" => &["why-codes"],
        "droid" => &["factory-ai"],
        "devin" => &["cognition"],
        _ => &[],
    };
    text.contains(id) || aliases.iter().any(|alias| text.contains(alias))
}
async fn search(
    State(app): State<App>,
    h: HeaderMap,
    uri: Uri,
    fixture: Fixture,
    Query(q): Query<QueryMap>,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let detect = uri.path().ends_with("detect");
    let count = if detect {
        100
    } else {
        q.get("maxResults")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(50)
            .clamp(1, 200)
    };
    let stars = q
        .get("minStars")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1);
    let filter = q.get("query").cloned().unwrap_or_default().to_lowercase();
    let score = q
        .get("minScore")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.);
    let Ok(c) = client() else {
        return plain(502, "Search unavailable");
    };
    let mut skills = vec![];
    let mut errors = vec![];
    for page in 1..=count.div_ceil(100) {
        let req = c
            .get(url("https://api.github.com/search/repositories", &fixture))
            .header("user-agent", "OmniRoute")
            .query(&[
                ("q", format!("topic:agent-skills stars:>={stars}")),
                ("sort", "stars".into()),
                ("per_page", count.min(100).to_string()),
                ("page", page.to_string()),
            ]);
        let Ok((StatusCode::OK, v)) = fetch(req).await else {
            errors.push("GitHub search unavailable");
            break;
        };
        for item in arr(&v["items"]) {
            let full = string(&item["full_name"]);
            let desc = string(&item["description"]);
            let n = item["stargazers_count"].as_u64().unwrap_or_default();
            let text = format!("{full} {desc}").to_lowercase();
            if !text.contains(&filter) || n < stars || !full.split('/').all(segment) {
                continue;
            }
            let rating = (0.4
                + (n as f64 + 1.).log10() * 0.1
                + if text.contains("skill") { 0.1 } else { 0. })
            .min(1.);
            if rating < score {
                continue;
            }
            skills.push(json!({"fullName":full,"stars":n,"description":desc.chars().take(300).collect::<String>(),"score":(rating*10000.).round()/10000.,"license":item["license"]["spdx_id"],"hasSkillFile":item["hasSkillFile"]==true}))
        }
    }
    skills.truncate(count);
    let mut result = if !detect {
        json!({"skills":skills,"total":skills.len()})
    } else {
        let mut tools = json!({});
        let mut installed = vec![];
        for (id, items) in billing::PUBLIC["commands"].as_object().unwrap() {
            let (row, _) = crate::agents::cli_availability(id, items);
            if row["installed"] == true {
                installed.push(id.as_str());
            }
            tools[id] = row;
        }
        let matched = |tool: &str, skill: &Value| {
            let repo = string(&skill["fullName"]);
            json!({"toolId":tool,"toolName":tool,"skillName":repo.rsplit('/').next(),"repo":repo,"htmlUrl":format!("https://github.com/{repo}"),"score":skill["score"],"stars":skill["stars"],"description":string(&skill["description"]).chars().take(200).collect::<String>()})
        };
        let mut matches = vec![];
        for skill in &skills {
            let text = format!(
                "{} {}",
                string(&skill["fullName"]),
                string(&skill["description"])
            )
            .to_lowercase();
            if let Some(tool) = installed.iter().find(|id| tool_match(id, &text)) {
                matches.push(matched(tool, skill));
            }
        }
        let remaining: Vec<_> = installed
            .iter()
            .filter(|id| !matches.iter().any(|m| m["toolId"] == **id))
            .collect();
        for (skill, tool) in skills
            .iter()
            .filter(|s| s["score"].as_f64().unwrap_or_default() >= 0.4)
            .take(10)
            .zip(remaining.iter().cycle())
        {
            matches.push(matched(tool, skill));
        }
        let total = matches.len();
        matches.truncate(50);
        json!({"tools":tools,"installedToolIds":installed,"matchedSkills":matches,"totalSkills":skills.len(),"totalMatched":total})
    };
    if !errors.is_empty() {
        result[if detect { "searchErrors" } else { "errors" }] = json!(errors)
    }
    Json(result).into_response()
}
async fn install(
    State(app): State<App>,
    h: HeaderMap,
    fixture: Fixture,
    Json(v): Json<Value>,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    match app.store.run(|db|panel::getv(db,"settings","skillsProvider")).await{
 Ok(p) if p=="skillsmp"=>return (StatusCode::CONFLICT,Json(json!({"error":"Active skills provider is not skills.sh. Switch provider in Settings → Memory & Skills."}))).into_response(),
 Err(e)=>return internal(e),_=>{}
 }
    let source = string(&v["source"]);
    let skill = string(&v["skillId"]);
    if source.split('/').count() != 2
        || !source.split('/').all(segment)
        || source.len() > 140
        || source.len() < 3
        || skill.len() > 100
        || skill.contains('.')
        || !segment(skill)
        || !(1..=64).contains(&string(&v["name"]).len())
        || !(1..=1024).contains(&string(&v["description"]).len())
        || !segment(string(&v["version"]))
    {
        return bad("Invalid skill");
    }
    let target = url(
        &format!("https://raw.githubusercontent.com/{source}/main/skills/{skill}/SKILL.md"),
        &fixture,
    );
    let Ok(c) = client() else {
        return plain(502, "Skill download failed");
    };
    let Ok(mut res) = c.get(target).send().await else {
        return plain(502, "Skill download failed");
    };
    if !res.status().is_success() {
        return plain(502, "Skill download failed");
    }
    let mut bytes = vec![];
    loop {
        match res.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= 512 * 1024 => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return plain(502, "Skill download failed"),
        }
    }
    let Ok(content) = String::from_utf8(bytes) else {
        return bad("Invalid SKILL.md");
    };
    if content.trim().is_empty() {
        return bad("Empty SKILL.md");
    }
    let handler = format!(
        "// Installed from skills.sh\n// Source: {source}/{skill}\n// SKILL.md content:\n{content}"
    );
    app.store
        .run(move |db| {
            let schema = json!({"input":{"content":"string"},"output":{"result":"string"}});
            let id = crate::catalog::save_skill(
                db,
                &v,
                "system",
                string(&v["version"]),
                &schema,
                &handler,
                Some("skillssh"),
            )?;
            Ok(Json(json!({"success":true,"id":id})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

async fn chaos(
    State(app): State<App>,
    policy: Policy,
    h: HeaderMap,
    uri: Uri,
    Json(v): Json<Value>,
) -> Response {
    let external = uri.path().contains("/collect/");
    if !external && !auth::valid(&app, &h) {
        return denied();
    }
    let key = policy.as_ref().map(|p| p.id.clone());
    if external
        && key.is_none()
        && !app.key.as_deref().is_some_and(|secret| {
            !secret.is_empty()
                && h.get(header::AUTHORIZATION)
                    .is_some_and(|v| v.as_bytes() == format!("Bearer {secret}").as_bytes())
        })
    {
        return plain(401, "Invalid API key");
    }
    let result = app.store.run(move |db| {
            let enabled = if let Some(id) = key {
                db.query_row(
                    "SELECT coalesce(chaos_mode_enabled,0) FROM api_keys WHERE id=?",
                    [id],
                    |r| r.get::<_, bool>(0),
                )?
            } else {
                true
            };
            let cfg = panel::getv(db, "settings", "chaosModeConfig")?;
            let accounts = rows(
                db,
                "SELECT id,provider,name,default_model FROM provider_connections WHERE is_active=1 ORDER BY priority,id",
                [],
            )?;
            Ok((enabled, cfg, accounts))
    }).await;
    let (enabled, cfg, accounts) = match result {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    if !enabled {
        return plain(
            403,
            "Chaos Mode is not enabled for this API key. Enable it in API Key settings.",
        );
    }
    if cfg["enabled"] != true {
        return plain(
            if external { 403 } else { 400 },
            if external {
                "Chaos Mode is not enabled globally. Enable it in Dashboard → Chaos Mode."
            } else {
                "Chaos Mode is not enabled. Enable it in Dashboard → Chaos Mode."
            },
        );
    }
    let task = string(&v["task"]);
    let selected = arr(&v["providers"]);
    let mode = v["mode"]
        .as_str()
        .or(cfg["defaultMode"].as_str())
        .unwrap_or("parallel");
    if !(1..=100000).contains(&task.len())
        || !matches!(mode, "parallel" | "collaborative")
        || selected.len() > 50
        || v.get("providers")
            .is_some_and(|p| !p.is_array() || arr(p).iter().any(|x| !nonempty(x)))
    {
        return bad("Invalid task or providers");
    }
    let overrides = arr(&cfg["providerOverrides"])
        .iter()
        .filter(|o| o["enabled"] == true)
        .collect::<Vec<_>>();
    let mut targets = vec![];
    for a in accounts {
        let matches = |p: &Value| a["id"] == *p || a["provider"] == *p;
        if policy.as_ref().is_some_and(|p| {
            (!p.connections.is_empty() && !p.connections.iter().any(|id| a["id"] == *id))
                || p.provider.as_ref().is_some_and(|id| a["provider"] != *id)
        }) {
            continue;
        }
        let over = overrides.iter().find(|o| matches(&o["providerId"]));
        if !selected.is_empty() && !selected.iter().any(matches)
            || selected.is_empty() && !overrides.is_empty() && over.is_none()
        {
            continue;
        }
        let model = over
            .map(|o| string(&o["modelId"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| string(&a["defaultModel"]))
            .to_owned();
        targets.push((a, model))
    }
    if targets.is_empty() || targets.len() > 50 || targets.iter().all(|(_, m)| m.is_empty()) {
        return plain(
            500,
            "No provider has a model set. Set a model for each provider on the Chaos Mode page or a default model on its connection.",
        );
    }
    let start = chrono::Utc::now().to_rfc3339();
    let max = v["maxTokens"]
        .as_u64()
        .or(cfg["maxTokens"].as_u64())
        .unwrap_or(4096)
        .clamp(1, 32768);
    let timeout = Duration::from_millis(
        cfg["timeoutMs"]
            .as_u64()
            .unwrap_or(120000)
            .clamp(100, 300000),
    );
    let system = v["systemPrompt"]
        .as_str()
        .or(cfg["systemPrompt"].as_str())
        .unwrap_or_default();
    let dispatch = |(a, model): (Value, String), previous: String| {
        let app = app.clone();
        let policy = policy.clone();
        async move {
            let t = Instant::now();
            let mut result = json!({"providerId":a["id"],"providerName":a["name"],"modelId":model,"status":"error","durationMs":0,"content":null});
            if model.is_empty() {
                result["error"] = json!(
                    "No model set for this provider. Set a model for it on the Chaos Mode page or a default model on the connection."
                );
                return result;
            }
            let mut messages = vec![];
            if !system.is_empty() {
                messages.push(json!({"role":"system","content":system}))
            }
            messages.push(json!({"role":"user","content":format!("{task}{previous}")}));
            let body = json!({"model":model,"messages":messages,"stream":false,"max_tokens":max});
            let mut req = Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            req.extensions_mut()
                .insert(proxy::TestConnection(string(&a["id"]).into()));
            if let Some(p) = policy {
                req.extensions_mut().insert(p.0);
            }
            let run = async {
                let res = proxy::forward(State(app), req).await;
                if !res.status().is_success() {
                    return None;
                }
                let bytes = to_bytes(res.into_body(), 2 * 1024 * 1024).await.ok()?;
                let value = serde_json::from_slice::<Value>(&bytes).ok()?;
                value["choices"][0]["message"]["content"]
                    .as_str()
                    .map(str::to_owned)
            };
            match tokio::time::timeout(timeout, run).await {
                Ok(Some(s)) => {
                    result["status"] = json!("success");
                    result["content"] = json!(s)
                }
                Ok(None) => result["error"] = json!("Provider request failed"),
                Err(_) => result["error"] = json!("Provider timed out"),
            }
            result["durationMs"] = json!(t.elapsed().as_millis());
            result
        }
    };
    let mut models = vec![];
    if mode == "parallel" {
        models = stream::iter(targets)
            .map(|t| dispatch(t, String::new()))
            .buffered(4)
            .collect()
            .await;
        models.sort_by_key(|r| {
            (
                r["status"] != "success",
                r["durationMs"].as_u64().unwrap_or_default(),
            )
        })
    } else {
        let mut previous = String::new();
        for target in targets {
            let out = dispatch(target, previous.clone()).await;
            if let Some(s) = out["content"].as_str() {
                previous = format!(
                    "\n\nPrevious response:\n{}",
                    s.chars().take(16000).collect::<String>()
                )
            }
            models.push(out)
        }
    }
    let mut out = json!({"task":task,"mode":mode,"startedAt":start,"totalProviders":models.len(),"totalResults":models.len(),"models":models});
    if mode == "collaborative"
        && let Some(s) = models.iter().rev().find_map(|m| m["content"].as_str())
    {
        out["summary"] = json!(s)
    }
    Json(out).into_response()
}
