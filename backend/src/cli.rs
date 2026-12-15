mod editors;
mod generator;
mod managed;
mod profiles;
mod reset;
// Fixed file mapping. Neither a route parameter nor snapshot content supplies a path.
use super::*;
use axum::{
    extract::Query,
    http::{HeaderMap, Method},
};
use rusqlite::OptionalExtension;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;
pub fn routes() -> Router<App> {
    let mut router = Router::new()
        .route(
            "/api/cli-tools/antigravity-mitm/alias",
            get(aliases).put(aliases),
        )
        .route(
            "/api/cli-tools/backups",
            get(handle).post(handle).delete(handle),
        )
        .route(
            "/api/cli-tools/codex-profiles",
            get(handle)
                .post(handle)
                .put(handle)
                .patch(profiles::patch)
                .delete(handle),
        )
        .route(
            "/api/cli-tools/guide-settings/{toolId}",
            get(handle).post(handle),
        )
        .route("/api/cli-tools/openclaw/auto-order", get(order));
    for path in [
        "/api/cli-tools/claude-settings",
        "/api/cli-tools/codex-settings",
        "/api/cli-tools/cline-settings",
        "/api/cli-tools/droid-settings",
        "/api/cli-tools/kilo-settings",
        "/api/cli-tools/openclaw-settings",
    ] {
        router = router.route(path, get(handle).post(handle).delete(handle));
    }
    router = router.route("/api/cli-tools/whycodes-settings", get(handle).post(handle));
    for tool in editors::TOOLS
        .iter()
        .chain(["letta", "qwen", "pi", "grok-build"].iter())
    {
        router = router.route(
            &format!("/api/cli-tools/{tool}-settings"),
            get(handle).post(handle).delete(handle),
        );
    }
    router.merge(generator::routes())
}
fn alias_effort(entry: &Value) -> Option<String> {
    let value = entry
        .get("reasoningEffort")?
        .as_str()?
        .trim()
        .to_ascii_lowercase();
    match value.as_str() {
        "extra" => Some("xhigh".into()),
        "none" | "low" | "medium" | "high" | "xhigh" | "max" => Some(value),
        _ => None,
    }
}

// Old dashboard settings store a model string. Reading a single tool upgrades
// its entries in memory and leaves the original SQLite record untouched.
fn alias_entries(mappings: &Value) -> Value {
    let mut result = json!({});
    if let Some(map) = mappings.as_object() {
        for (name, value) in map {
            if name.is_empty() || name == "__proto__" {
                continue;
            }
            let mut entry = json!({});
            if let Some(model) = value
                .as_str()
                .or_else(|| value["model"].as_str())
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                entry["model"] = json!(model);
            }
            if let Some(effort) = alias_effort(value) {
                entry["reasoningEffort"] = json!(effort);
            }
            if entry != json!({}) {
                result[name] = entry;
            }
        }
    }
    result
}

// The dashboard stores a separate model mapping for each tool.
async fn aliases(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    Query(mut query): Query<BTreeMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    const NS: &str = "mitmAlias";
    if method == Method::GET {
        return app
            .store
            .run(move |db| {
                let all = dashboard::values(db, NS)?;
                let aliases = match query.remove("tool").filter(|s| !s.is_empty()) {
                    Some(tool) => all
                        .get(&tool)
                        .map(alias_entries)
                        .unwrap_or_else(|| json!({})),
                    None => json!(all),
                };
                Ok(Json(json!({"aliases":aliases})).into_response())
            })
            .await
            .unwrap_or_else(internal);
    }
    let Ok(data) = serde_json::from_slice::<Value>(&body) else {
        return validation::invalid(vec![json!({"field":"body","message":"Invalid JSON body"})]);
    };
    let tool = data["tool"].as_str().unwrap_or_default().trim().to_owned();
    let mut details = validation::string_issues(&data, &["tool"]);
    if tool.is_empty() && data["tool"].is_string() {
        details = vec![json!({"field":"tool","message":"tool and mappings required"})];
    }
    let mut invalid_effort = false;
    if let Some(map) = data["mappings"].as_object() {
        for (name, value) in map {
            if !value.is_string()
                && (!value.is_object()
                    || ["model", "reasoningEffort"]
                        .iter()
                        .any(|k| value.get(*k).is_some_and(|v| !v.is_string())))
            {
                details.push(json!({"field":format!("mappings.{name}"),"message":"Invalid input"}));
            }
            if value["reasoningEffort"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
                && alias_effort(value).is_none()
            {
                invalid_effort = true;
            }
        }
    } else {
        let received = validation::kind(data.get("mappings"));
        details.push(json!({"field":"mappings","message":format!("Invalid input: expected record, received {received}")}));
    }
    if !details.is_empty() {
        return validation::invalid(details);
    }
    if invalid_effort {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Invalid reasoning effort"})),
        )
            .into_response();
    }
    let aliases = alias_entries(&data["mappings"]);
    app.store
        .run(move |db| {
            native::put(db, NS, &tool, &aliases)?;
            Ok(Json(json!({"success":true,"aliases":aliases})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
async fn order(State(app): State<App>) -> Response {
    app.store.run(|db|{
        let mut scores=BTreeMap::<String,u64>::new();
        for combo in dashboard::combo_rows(db)?{
            if let Some(list)=combo["models"].as_array(){
                for m in list{
                    let id=m["provider"].as_str().or_else(||m.as_str().or_else(||m["model"].as_str())?.split_once('/').map(|s|s.0));
                    if let Some(id)=id{*scores.entry(id.into()).or_default()+=10}
                }
            }
        }
        for row in native::rows(db,"SELECT provider,state FROM provider_connections JOIN domain_circuit_breakers ON provider_connections.id=domain_circuit_breakers.name",[])?{
            if let Some(n)=scores.get_mut(row["provider"].as_str().unwrap_or_default()){
                *n/=match row["state"].as_str(){Some("OPEN")=>10,Some("HALF_OPEN")=>2,_=>1}
            }
        }
        let mut items:Vec<_>=scores.into_iter().collect(); items.sort_by_key(|(_,n)|std::cmp::Reverse(*n));
        Ok(Json(json!({"provider":{"order":items.into_iter().map(|s|s.0).collect::<Vec<_>>(),"allow_fallbacks":true},"generated_at":chrono::Utc::now().to_rfc3339(),"source":"omniroute-auto-combo"})).into_response())
    }).await.unwrap_or_else(internal)
}
pub(crate) fn names(tool: &str) -> &'static [&'static str] {
    match tool {
        "hermes-agent" => &[
            ".hermes/config.yaml",
            ".hermes/.env",
            ".hermes/.first-setup.json",
        ],
        "hermes" => &[".hermes/config.yaml"],
        "omp" => &[".omp/agent/models.yml", ".omp/agent/config.yml"],
        "codewhale" => &[".codewhale/config.toml", ".deepseek/config.toml"],
        "deepseek-tui" => &[".config/deepseek-tui/config.toml"],
        "forge" => &[".forge/config.toml"],
        "jcode" => &[".jcode/config.toml"],
        "pi" => &[".pi/agent/models.json"],
        "whycodes" => &[".whycodes/config.toml"],
        "qwen" => &[".qwen/settings.json", ".qwen/.env"],
        "grok-build" => &[".grok/config.toml"],
        "letta" => &[
            ".letta/settings.json",
            ".letta/lc-local-backend/providers/auth.json",
            ".letta/lc-local-backend/providers/auth.json.omniroute-backup",
        ],
        "smelt" => &[".smelt/config.json"],
        "crush" => &[".config/crush/crush.json"],
        "claude" => &[".claude/settings.json"],
        "codex" => &[".codex/config.toml", ".codex/auth.json"],
        "cline" => &[".cline/data/globalState.json", ".cline/data/secrets.json"],
        "droid" => &[".factory/settings.json"],
        "kilo" => &[".local/share/kilo/auth.json"],
        "openclaw" => &[".openclaw/openclaw.json"],
        "opencode" => &[".config/opencode/opencode.json"],
        "continue" => &[".continue/config.json"],
        _ => &[],
    }
}
fn paths(home: &Path, tool: &str) -> Result<Vec<PathBuf>> {
    ensure!(!names(tool).is_empty(), "Unsupported tool");
    names(tool)
        .iter()
        .map(|s| {
            let mut path = home.to_owned();
            for part in s.split('/') {
                path.push(part);
                ensure!(!path.is_symlink(), "Symlinked CLI paths are not managed");
            }
            Ok(path)
        })
        .collect()
}
fn read(file: &Path) -> Result<Option<String>> {
    match fs::metadata(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_file() && m.len() <= 2 * 1024 * 1024 => Ok(Some(fs::read_to_string(file)?)),
        _ => anyhow::bail!("Unreadable CLI config"),
    }
}
fn write(file: &Path, text: Option<&str>) -> Result<()> {
    let Some(text) = text else {
        if file.exists() {
            fs::remove_file(file)?
        }
        return Ok(());
    };
    let dir = file.parent().unwrap();
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".omniroute-{}", Uuid::new_v4()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&temp)?;
    let result = f
        .write_all(text.as_bytes())
        .and_then(|_| f.sync_all())
        .and_then(|_| fs::rename(&temp, file));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    Ok(result?)
}
type Files = Vec<Option<String>>;
fn apply(files: &[PathBuf], old: &Files, new: &Files) -> Result<()> {
    ensure!(new.len() == files.len(), "Wrong snapshot format");
    for (i, path) in files.iter().enumerate() {
        if old[i] == new[i] {
            continue;
        }
        if let Err(e) = write(path, new[i].as_deref()) {
            for j in 0..i {
                let _ = write(&files[j], old[j].as_deref());
            }
            return Err(e);
        }
    }
    Ok(())
}
fn object(body: Option<&str>) -> Result<Value> {
    let v: Value = serde_json::from_str(body.unwrap_or("{}"))?;
    ensure!(v.is_object(), "Expected an object");
    Ok(v)
}
fn merge(v: &mut Value, keys: &[&str], fields: Value) -> Result<()> {
    let mut cursor = v;
    for k in keys {
        if cursor[*k].is_null() {
            cursor[*k] = json!({})
        }
        ensure!(cursor[*k].is_object(), "Incompatible configuration");
        cursor = &mut cursor[*k];
    }
    cursor
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    Ok(())
}
fn change(tool: &str, old: &Files, data: &Value, port: u16) -> Result<Files> {
    let default = format!("http://127.0.0.1:{port}");
    let base = data["baseUrl"]
        .as_str()
        .or_else(|| data["env"]["ANTHROPIC_BASE_URL"].as_str())
        .unwrap_or(&default)
        .trim_end_matches('/');
    let parsed = reqwest::Url::parse(base)?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "Invalid base URL"
    );
    let url = format!("{}/v1", base.trim_end_matches("/v1"));
    let model = data["model"].as_str().unwrap_or_default().trim();
    ensure!(
        tool == "claude" || (!model.is_empty() && model.len() <= 512),
        "Missing model"
    );
    let key = data["apiKey"]
        .as_str()
        .filter(|v| !v.is_empty())
        .unwrap_or("sk_omniroute");
    let mut out = old.clone();
    if tool == "codex" {
        use toml_edit::{DocumentMut, Item, Table, value};
        let mut doc = old[0].as_deref().unwrap_or("").parse::<DocumentMut>()?;
        doc["model"] = value(model);
        doc["model_provider"] = value("omniroute");
        let mut provider = Table::new();
        provider["name"] = value("OmniRoute");
        provider["base_url"] = value(&url);
        provider["wire_api"] = value("responses");
        let providers = doc
            .entry("model_providers")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| anyhow::anyhow!("Expected provider table"))?;
        providers.insert("omniroute", Item::Table(provider));
        out[0] = Some(doc.to_string());
        let mut auth = object(old[1].as_deref())?;
        auth["OPENAI_API_KEY"] = json!(key);
        out[1] = Some(serde_json::to_string_pretty(&auth)?);
        return Ok(out);
    }
    let mut v = object(old[0].as_deref())?;
    match tool {
        "claude" => {
            let mut env = data["env"].clone();
            let allowed = [
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_MODEL",
                "ANTHROPIC_SMALL_FAST_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
                "CLAUDE_CODE_SUBAGENT_MODEL",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
                "API_TIMEOUT_MS",
            ];
            ensure!(
                env.as_object().is_some_and(|m| !m.is_empty()
                    && m.iter().all(|(k, v)| allowed.contains(&k.as_str())
                        && v.as_str().is_some_and(|s| s.len() <= 10000))),
                "Invalid Claude variables"
            );
            env["ANTHROPIC_BASE_URL"] = json!(url);
            if data["apiKey"].is_string() {
                env["ANTHROPIC_AUTH_TOKEN"] = json!(key)
            }
            merge(&mut v, &["env"], env)?;
        }
        "cline" => {
            merge(
                &mut v,
                &[],
                json!({"actModeApiProvider":"openai","planModeApiProvider":"openai","openAiBaseUrl":url.trim_end_matches("/v1"),"openAiModelId":model,"planModeOpenAiModelId":model}),
            )?;
            let mut secrets = object(old[1].as_deref())?;
            secrets["openAiApiKey"] = json!(key);
            out[1] = Some(serde_json::to_string_pretty(&secrets)?)
        }
        "kilo" => {
            v["openai-compatible"] =
                json!({"type":"api-key","baseUrl":url,"model":model,"apiKey":key})
        }
        "openclaw" => {
            merge(
                &mut v,
                &["agents", "defaults", "model"],
                json!({"primary":format!("omniroute/{model}")}),
            )?;
            merge(
                &mut v,
                &["models", "providers"],
                json!({"omniroute":{"api":"openai-completions","apiKey":key,"baseUrl":url,"models":[{"id":model,"name":model.rsplit('/').next()}]}}),
            )?;
        }
        "opencode" => merge(
            &mut v,
            &["provider"],
            json!({"omniroute":{"npm":"@ai-sdk/openai-compatible","name":"OmniRoute","options":{"baseURL":url,"apiKey":key},"models":{(model):{"name":model}}}}),
        )?,
        "continue" | "droid" => {
            let droid = tool == "droid";
            let field = if droid { "customModels" } else { "models" };
            if v[field].is_null() {
                v[field] = json!([])
            }
            let models = v[field]
                .as_array_mut()
                .ok_or_else(|| anyhow::anyhow!("Incompatible model list"))?;
            if droid {
                models.retain(|v| v["id"] != "custom:OmniRoute-0");
                models.insert(0,json!({"model":model,"id":"custom:OmniRoute-0","index":0,"baseUrl":url,"apiKey":key,"displayName":model,"maxOutputTokens":131072,"noImageSupport":false,"provider":"openai"}));
            } else {
                models.retain(|v| !(v["apiBase"] == url && v["model"] == model));
                models.push(json!({"apiBase":url,"title":model,"model":model,"provider":"openai","apiKey":key}));
            }
        }
        _ => anyhow::bail!("Unknown tool"),
    }
    out[0] = Some(serde_json::to_string_pretty(&v)?);
    Ok(out)
}
pub(crate) fn configuration_status(tool: &str) -> Result<&'static str> {
    let files = paths(&cli_root()?, tool)?;
    let Some(path) = files.first() else {
        return Ok("unknown");
    };
    let Some(raw) = read(path)? else {
        return Ok("not_configured");
    };
    let state = status(tool, path, Some(&raw))?;
    Ok(match state["hasOmniRoute"].as_bool() {
        Some(true) => "configured",
        Some(false) => "not_configured",
        None => "unknown",
    })
}

fn status(tool: &str, path: &Path, raw: Option<&str>) -> Result<Value> {
    let mut result = agents::runtime(tool, if tool == "kilo" { "kilocode" } else { tool });
    result["settingsPath"] = json!(path);
    result["configPath"] = json!(path);
    if tool == "codex" {
        let doc = raw.unwrap_or("").parse::<toml_edit::DocumentMut>()?;
        let mut config = toml_edit::DocumentMut::new();
        for k in ["model", "model_provider"] {
            if let Some(value) = doc.get(k).and_then(|v| v.as_str()) {
                config[k] = toml_edit::value(value)
            }
        }
        if let Some(url) = doc
            .get("model_providers")
            .and_then(|v| v.get("omniroute"))
            .and_then(|v| v.get("base_url"))
            .and_then(|v| v.as_str())
        {
            config["model_providers"]["omniroute"]["base_url"] = toml_edit::value(url)
        }
        result["hasOmniRoute"] =
            json!(doc.get("model_provider").and_then(|v| v.as_str()) == Some("omniroute"));
        result["config"] = json!(config.to_string());
    } else {
        let v = object(raw)?;
        let settings = match tool {
            "claude" => {
                let mut e = json!({});
                if let Some(fields) = v["env"].as_object() {
                    for (k, value) in fields {
                        if k == "ANTHROPIC_BASE_URL"
                            || (k.starts_with("ANTHROPIC_") && k.ends_with("_MODEL"))
                        {
                            e[k] = value.clone()
                        }
                    }
                }
                result["hasOmniRoute"] = json!(e["ANTHROPIC_BASE_URL"].is_string());
                json!({"env":e})
            }
            "cline" => {
                result["hasOmniRoute"] =
                    json!(v["actModeApiProvider"] == "openai" && v["openAiBaseUrl"].is_string());
                json!({"actModeApiProvider":v["actModeApiProvider"],"planModeApiProvider":v["planModeApiProvider"],"openAiModelId":v["openAiModelId"],"planModeOpenAiModelId":v["planModeOpenAiModelId"],"openAiBaseUrl":v["openAiBaseUrl"]})
            }
            "openclaw" => {
                let cfg = &v["models"]["providers"]["omniroute"];
                result["hasOmniRoute"] = json!(cfg.is_object());
                json!({"agents":{"defaults":{"model":{"primary":v["agents"]["defaults"]["model"]["primary"]}}},"models":{"providers":{"omniroute":{"baseUrl":cfg["baseUrl"],"models":cfg["models"]}}}})
            }
            "kilo" => {
                let cfg = &v["openai-compatible"];
                result["hasOmniRoute"] = json!(cfg.is_object());
                result["authPath"] = json!(path);
                json!({"openai-compatible":{"model":cfg["model"],"baseUrl":cfg["baseUrl"]}})
            }
            _ => {
                let models = v["customModels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|v| v["id"] == "custom:OmniRoute-0")
                    .map(|m| json!({"id":m["id"],"baseUrl":m["baseUrl"],"model":m["model"]}))
                    .collect::<Vec<_>>();
                result["hasOmniRoute"] = json!(!models.is_empty());
                json!({"customModels":models})
            }
        };
        result["settings"] = settings;
    }
    Ok(result)
}
fn load_list(dir: &Path, secret: &Secrets, tool: Option<&str>) -> Result<Vec<Value>> {
    let mut entries = vec![];
    if dir.is_dir() {
        for file in fs::read_dir(dir)? {
            let file = file?;
            if !file.file_type()?.is_file() {
                continue;
            }
            let id = file.file_name().to_string_lossy().into_owned();
            if Uuid::parse_str(&id).is_err() {
                continue;
            }
            let record: Value =
                serde_json::from_str(&secret.decode(fs::read_to_string(file.path())?)?)?;
            if tool.is_none_or(|t| record["tool"] == t) {
                entries.push(record)
            }
        }
    }
    entries.sort_by(|a, b| b["createdAt"].as_str().cmp(&a["createdAt"].as_str()));
    Ok(entries)
}
fn backup(
    dir: &Path,
    secret: &Secrets,
    tool: &str,
    name: &str,
    files: &Files,
    applied: Option<&Files>,
) -> Result<String> {
    let id = Uuid::new_v4().to_string();
    let managed = applied.and_then(|files| reset::endpoint(tool, files));
    let item = json!({"managed":managed,"tool":tool,"id":id,"backupId":id,"name":name,"createdAt":chrono::Utc::now().to_rfc3339(),"files":files,"hasConfig":files[0].is_some(),"hasAuth":files.get(1).is_some_and(Option::is_some)});
    write(&dir.join(&id), Some(&secret.encode(&item.to_string())?))?;
    Ok(id)
}
async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    method: Method,
    Query(q): Query<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    // Axum also dispatches HEAD to GET handlers. It must never write files.
    let method = if method == Method::HEAD {
        Method::GET
    } else {
        method
    };
    if method != Method::GET
        && matches!(
            env::var("CLI_ALLOW_CONFIG_WRITES").as_deref(),
            Ok("false" | "0")
        )
    {
        return error(StatusCode::FORBIDDEN, "CLI configuration is read only");
    }
    let mut data = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice::<Value>(&bytes).unwrap_or_default()
    };

    let path = uri.path();
    let profiles = path.ends_with("/codex-profiles");
    let backups = path.ends_with("/backups");
    let last = path.rsplit('/').next().unwrap();
    let tool = if profiles {
        "codex"
    } else if backups {
        q.get("tool")
            .or_else(|| q.get("toolId"))
            .map(String::as_str)
            .or_else(|| data["tool"].as_str())
            .or_else(|| data["toolId"].as_str())
            .unwrap_or_default()
    } else if path.contains("/guide-settings/") {
        if method == Method::GET || method == Method::HEAD {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"GET not supported for this tool"})),
            )
                .into_response();
        }
        if !matches!(last, "opencode" | "continue") {
            return bad("Invalid guide tool");
        }
        last
    } else {
        last.trim_end_matches("-settings")
    }
    .to_owned();
    let managed = !backups
        && matches!(
            tool.as_str(),
            "letta" | "qwen" | "pi" | "grok-build" | "whycodes"
        );
    let editor = managed || (!backups && editors::TOOLS.contains(&tool.as_str()));
    let preview = tool == "whycodes" && (data["dryRun"] == true || data["preview"] == true);
    let overwrite = data["overwrite"] == true;
    let optional_model = managed
        && data.is_object()
        && method == Method::POST
        && matches!(tool.as_str(), "letta" | "whycodes")
        && data.get("model").is_none();
    if optional_model {
        // The generic validator expects a model even for auth-only tools.
        data["model"] = "default".into();
    }
    if editor && method == Method::POST {
        if serde_json::from_slice::<Value>(&bytes).is_err() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid JSON body"}})),
            )
                .into_response();
        }
        if let Err(details) = editors::validate(&tool, &mut data) {
            return validation::invalid(details);
        }
        if optional_model {
            data.as_object_mut().unwrap().remove("model");
        }
    } else if !data.is_object() {
        return bad("Expected configuration object");
    }
    if names(&tool).is_empty() && !(backups && method == Method::GET && tool.is_empty()) {
        return bad("Unsupported tool");
    }
    if method == Method::POST
        && !profiles
        && !backups
        && let Some(id) = data["keyId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
    {
        let key = app
            .store
            .run(move |db| {
                Ok(db
                    .query_row(
                        "SELECT key FROM api_keys WHERE id=? AND is_active=1",
                        [id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?)
            })
            .await;
        let Ok(Some(key)) = key else {
            return bad("Unknown client key");
        };
        let base = data["baseUrl"]
            .as_str()
            .or_else(|| data["env"]["ANTHROPIC_BASE_URL"].as_str());
        if let Some(url) = base
            && !reqwest::Url::parse(url).is_ok_and(|u| {
                matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                    && u.port_or_known_default() == Some(app.server.as_ref().unwrap().port)
            })
        {
            return bad("Managed keys require the local OmniRoute URL");
        }
        let Ok(key) = app.shared.as_ref().unwrap().decode(key) else {
            return bad("Client key unavailable");
        };
        data["apiKey"] = key.into();
    }
    if tool == "whycodes"
        && method == Method::POST
        && data["apiKey"].as_str().is_none_or(|s| s.trim().is_empty())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"API key is required"})),
        )
            .into_response();
    }
    let stamp = (editor && !preview && method != Method::GET)
        .then(|| (tool.clone(), method == Method::POST));
    let state = app.clone();
    let run = move || -> Result<Value> {
        let server = state.server.as_ref().unwrap();
        let _guard = server
            .cli
            .lock()
            .map_err(|_| anyhow::anyhow!("Configuration busy"))?;
        let secret = state.shared.as_ref().unwrap();
        let backups_dir = server.data.join("cli-backups");
        let dir = if profiles {
            server.data.join("cli-profiles")
        } else {
            backups_dir.clone()
        };
        if (profiles || backups) && method == Method::GET {
            let mut records = load_list(&dir, secret, (!tool.is_empty()).then_some(tool.as_str()))?;
            for item in &mut records {
                if profiles {
                    profiles::metadata(item);
                }
                item.as_object_mut().unwrap().remove("files");
                item.as_object_mut().unwrap().remove("managed");
            }
            if profiles {
                records.sort_by_cached_key(|item| {
                    item["name"].as_str().unwrap_or_default().to_lowercase()
                });
                return Ok(json!({"profiles":records}));
            }
            if tool.is_empty() {
                let mut groups: BTreeMap<String, Vec<Value>> = [
                    "claude",
                    "codex",
                    "droid",
                    "openclaw",
                    "cline",
                    "kilo",
                    "qwen",
                    "grok-build",
                ]
                .into_iter()
                .map(|k| (k.to_owned(), vec![]))
                .collect();
                for entry in records {
                    groups
                        .entry(entry["tool"].as_str().unwrap_or_default().into())
                        .or_default()
                        .push(entry)
                }
                return Ok(json!({"backups":groups}));
            }
            return Ok(json!({"tool":tool,"backups":records}));
        }
        if editor {
            let files = paths(&cli_root()?, &tool)?;
            if managed {
                data["dryRun"] = json!(preview);
                data["overwrite"] = json!(overwrite);
                return managed::configure(&tool, &files, &method, &data, &backups_dir, secret);
            }
            return editors::configure(&tool, &files, &method, &data, &backups_dir, secret);
        }
        if method == Method::GET && env::var_os("HOME").is_none_or(|v| v.is_empty()) {
            let mut empty = status(&tool, Path::new(""), None)?;
            for key in ["settingsPath", "configPath", "authPath"] {
                if empty.get(key).is_some() {
                    empty[key] = Value::Null;
                }
            }
            return Ok(empty);
        }
        let root = cli_root()?;
        let files = paths(&root, &tool)?;
        if method == Method::GET {
            return status(&tool, &files[0], read(&files[0])?.as_deref());
        }
        let old: Files = files.iter().map(|p| read(p)).collect::<Result<_>>()?;
        if profiles && method == Method::POST {
            let name = data["name"].as_str().unwrap_or_default().trim();
            ensure!(
                !name.is_empty() && name.len() <= 128 && old.iter().any(Option::is_some),
                "Empty profile"
            );
            let id = backup(&dir, secret, &tool, name, &old, None)?;
            return Ok(json!({"success":true,"profileId":id,"name":name}));
        }
        let new = if profiles || backups {
            let list = load_list(&dir, secret, Some(&tool))?;
            let key = if profiles { "profileId" } else { "backupId" };
            let id = data[key].as_str().unwrap_or_default().trim();
            ensure!(Uuid::parse_str(id).is_ok(), "Invalid snapshot id");
            let record = list.iter().find(|v| v["id"] == id);
            let Some(record) = record else {
                anyhow::bail!("No matching snapshot")
            };
            if method == Method::DELETE {
                fs::remove_file(dir.join(record["id"].as_str().unwrap()))?;
                return Ok(json!({"success":true}));
            }
            serde_json::from_value(record["files"].clone())?
        } else if method == Method::DELETE {
            if let Some(url) = reset::endpoint(&tool, &old) {
                let known = load_list(&dir, secret, Some(&tool))?
                    .iter()
                    .any(|r| r["managed"] == url);
                let local = reqwest::Url::parse(&url).is_ok_and(|url| {
                    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                        && url.port_or_known_default() == Some(server.port)
                });
                ensure!(known || local, "Unmanaged endpoint");
            }
            reset::disconnect(&tool, &old)?
        } else {
            change(&tool, &old, &data, server.port)?
        };
        let id = backup(
            &backups_dir,
            secret,
            &tool,
            "Before configuration change",
            &old,
            if method == Method::POST && !backups {
                Some(&new)
            } else {
                None
            },
        )?;
        apply(&files, &old, &new)?;
        let mut result = json!({"success":true,"backupId":id,"configPath":files[0],"settingsPath":files[0],"message":"Configuration updated"});
        if profiles {
            result["profileId"] = data["profileId"].clone();
        }
        Ok(result)
    };
    match tokio::task::spawn_blocking(run).await {
        Ok(Ok(v)) => {
            if editor && v.get("error").is_some() {
                return (StatusCode::CONFLICT, Json(v)).into_response();
            }
            if let Some((tool, post)) = stamp {
                let _ = app
                    .store
                    .run(move |db| {
                        if post {
                            let now = chrono::Utc::now()
                                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                            db.execute(
                                "INSERT OR REPLACE INTO key_value(namespace,key,value)
                             VALUES('cliToolLastConfig',?,?)",
                                rusqlite::params![tool, json!(now).to_string()],
                            )?;
                        } else {
                            db.execute(
                            "DELETE FROM key_value WHERE namespace='cliToolLastConfig' AND key=?",
                            [tool]
                        )?;
                        }
                        Ok(())
                    })
                    .await;
            }
            Json(v).into_response()
        }
        Ok(Err(_)) => bad("Invalid CLI settings, unavailable file or missing backup"),
        Err(e) => internal(e.into()),
    }
}

pub(crate) fn cli_root() -> Result<PathBuf> {
    let home = PathBuf::from(
        env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Missing HOME"))?,
    )
    .canonicalize()?;
    let mut root = home.clone();
    if let Ok(s) = env::var("CLI_CONFIG_HOME")
        && !s.is_empty()
    {
        let candidate = PathBuf::from(s);
        ensure!(
            candidate.starts_with(&home)
                && !candidate
                    .components()
                    .any(|c| c == std::path::Component::ParentDir),
            "Invalid CLI root"
        );
        fs::create_dir_all(&candidate)?;
        root = candidate.canonicalize()?;
        ensure!(root.starts_with(&home), "Outside home");
    }

    Ok(root)
}
pub async fn reset_cloud_url(app: App, cloud_url: String) -> Result<bool> {
    if matches!(
        env::var("CLI_ALLOW_CONFIG_WRITES").as_deref(),
        Ok("false" | "0")
    ) {
        return Ok(false);
    }
    tokio::task::spawn_blocking(move || {
        let server = app.server.as_ref().unwrap();
        let _guard = server
            .cli
            .lock()
            .map_err(|_| anyhow::anyhow!("Configuration busy"))?;
        let files = paths(&cli_root()?, "claude")?;
        let Some(raw) = read(&files[0])? else {
            return Ok(false);
        };
        let mut data: Value = serde_json::from_str(&raw)?;
        if data["env"]["ANTHROPIC_BASE_URL"] != cloud_url {
            return Ok(false);
        }
        data["env"]["ANTHROPIC_BASE_URL"] = json!(format!("http://127.0.0.1:{}", server.port));
        write(&files[0], Some(&serde_json::to_string_pretty(&data)?))?;
        Ok(true)
    })
    .await?
}
