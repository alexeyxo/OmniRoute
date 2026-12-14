use super::*;
use serde_yaml_ng::{from_str, to_string};
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/cli-tools/config", get(handle).post(handle))
        .route("/api/cli-tools/apply", post(handle))
        .route(
            "/api/cli-tools/omp-settings",
            get(handle).post(handle).delete(handle),
        )
        .route(
            "/api/cli-tools/hermes-agent-settings",
            get(handle).post(handle),
        )
}
fn invalid(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{"message":msg,"type":"invalid_request_error","code":"bad_request"}})),
    )
        .into_response()
}
async fn handle(
    State(app): State<App>,
    h: HeaderMap,
    uri: axum::http::Uri,
    m: Method,
    Query(q): Query<BTreeMap<String, String>>,
    b: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let read = m == Method::GET || m == Method::HEAD;
    let path = uri.path().rsplit('/').next().unwrap().to_owned();
    let mut data = if read || m == Method::DELETE {
        json!({})
    } else {
        serde_json::from_slice(&b).unwrap_or_default()
    };
    if path == "config" && read {
        if q.keys().any(|k| k != "baseUrl") {
            return invalid(
                "Invalid preview query; use x-omniroute-config-api-key for credentials",
            );
        }
        let Some(k) = h
            .get("x-omniroute-config-api-key")
            .and_then(|h| h.to_str().ok())
            .filter(|k| !k.trim().is_empty())
        else {
            let mut r = invalid("x-omniroute-config-api-key header is required");
            r.headers_mut()
                .insert("cache-control", HeaderValue::from_static("no-store"));
            return r;
        };
        data = json!({"apiKey":k,"baseUrl":q.get("baseUrl")})
    }
    let preview = path == "config" || data["dryRun"] == true || data["preview"] == true;
    if !read
        && !preview
        && matches!(
            env::var("CLI_ALLOW_CONFIG_WRITES").as_deref(),
            Ok("false" | "0")
        )
    {
        return error(StatusCode::FORBIDDEN, "CLI configuration is read only");
    }
    if !data.is_object() {
        return invalid("Invalid config request");
    }
    if path == "hermes-agent-settings"
        && let Some(id) = data["keyId"].as_str()
    {
        let id = id.to_string();
        if let Ok(Some(raw)) = app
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
            .await
            && let Ok(s) = app.shared.as_ref().unwrap().decode(raw)
        {
            data["apiKey"] = json!(s)
        }
    }
    let generic = path == "config" || path == "apply";
    let mut r = match tokio::task::spawn_blocking(move || {
        let server = app.server.as_ref().unwrap();
        let _guard = server
            .cli
            .lock()
            .map_err(|_| anyhow::anyhow!("CLI lock unavailable"))?;
        let dir = cli_root()?;
        let tool = match path.as_str() {
            "hermes-agent-settings" => "hermes-agent",
            "omp-settings" => "omp",
            _ => data["toolId"].as_str().unwrap_or_default(),
        };
        let url = data["baseUrl"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("http://localhost:{}/v1", server.port));
        let parsed = url::Url::parse(&url)?;
        ensure!(
            matches!(parsed.scheme(), "http" | "https")
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.query().is_none()
                && parsed.fragment().is_none(),
            "Invalid URL"
        );
        let base = format!("{}/v1", url.trim_end_matches('/').trim_end_matches("/v1"));
        let secret = app.shared.as_ref().unwrap();
        let backups = server.data.join("cli-backups");
        if generic {
            let key = data["apiKey"].as_str().unwrap_or_default();
            ensure!(!key.is_empty(), "Missing apiKey");
            if !read {
                ensure!(
                    data.as_object().unwrap().keys().all(|k| matches!(
                        k.as_str(),
                        "toolId" | "model" | "baseUrl" | "apiKey"
                    ) || path == "apply" && k == "dryRun"),
                    "Invalid field"
                )
            }
            let tools = [
                "claude", "codex", "opencode", "cline", "kilo", "continue", "hermes", "whycodes",
            ];
            let mut configs = vec![];
            for name in tools {
                if !read && tool != name {
                    continue;
                }
                let files = paths(&dir, name)?;
                let old = files
                    .iter()
                    .map(|p| self::read(p))
                    .collect::<Result<Files>>()?;
                let model = data["model"].as_str().unwrap_or(if name == "claude" {
                    "claude-3-5-sonnet-20241022"
                } else {
                    "gpt-4o"
                });
                let next = generate(name, &old, &base, key, model, server.port)?;
                let content = next[0].as_deref().unwrap_or_default();
                let redacted = redact(content, key);
                let mut view = json!({"content":redacted,"configPath":files[0]});
                if read {
                    view["success"] = true.into();
                    configs.push(view);
                    continue;
                }
                if path == "apply" {
                    if preview {
                        view["dryRun"] = true.into()
                    } else {
                        let saved =
                            backup(&backups, secret, name, "Before apply", &old, Some(&next))?;
                        apply(&files, &old, &next)?;
                        view["success"] = true.into();
                        view["backupPath"] = json!(backups.join(saved))
                    }
                }
                return Ok(view);
            }
            ensure!(read, "Unknown tool");
            return Ok(json!({"configs":configs}));
        }
        let files = paths(&dir, tool)?;
        let old = files
            .iter()
            .map(|p| self::read(p))
            .collect::<Result<Files>>()?;
        let mut new = old.clone();
        let view = if tool == "omp" {
            omp(&files, &mut new, read, m == Method::DELETE, &data, &base)?
        } else {
            hermes(&files, &mut new, read, &data, &base)?
        };
        if !read && !preview {
            backup(&backups, secret, tool, "Before apply", &old, Some(&new))?;
            apply(&files, &old, &new)?;
            if tool == "omp"
                && let Err(e) = omp_db(
                    &files[0].with_file_name("agent.db"),
                    &data,
                    &base,
                    m == Method::DELETE,
                )
            {
                apply(&files, &new, &old)?;
                return Err(e);
            }
        }
        Ok::<_, anyhow::Error>(view)
    })
    .await
    {
        Ok(Ok(v)) => Json(v).into_response(),
        _ => invalid("Invalid config request"),
    };
    if generic {
        r.headers_mut()
            .insert("cache-control", HeaderValue::from_static("no-store"));
    }
    r
}
fn redact(text: &str, key: &str) -> String {
    let escaped = serde_json::to_string(key).unwrap_or_default();
    let s = text
        .replace(escaped.trim_matches('"'), "[REDACTED]")
        .replace(key, "[REDACTED]");
    let re=regex::Regex::new(r#"(?im)(["']?[a-z0-9_-]*(?:key|token|secret|password)["']?\s*[:=]\s*)("[^"\n]*"|[^,\n}]+)"#).unwrap();
    re.replace_all(&s, "${1}\"[REDACTED]\"").into_owned()
}
fn generate(
    name: &str,
    old: &Files,
    base: &str,
    key: &str,
    model: &str,
    port: u16,
) -> Result<Files> {
    let mut out = old.clone();
    match name {
        "claude" => {
            let mut v = object(old[0].as_deref())?;
            v["model"] = json!(model);
            merge(
                &mut v,
                &["env"],
                json!({"ANTHROPIC_BASE_URL":base.trim_end_matches("/v1"),"ANTHROPIC_AUTH_TOKEN":key,"ANTHROPIC_MODEL":model,"CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY":"1"}),
            )?;
            out[0] = Some(serde_json::to_string_pretty(&v)?)
        }
        "hermes" => {
            let mut v = yaml(&old[0])?;
            merge(
                &mut v,
                &["model"],
                json!({"default":model,"provider":"omniroute","base_url":base,"api_key":key}),
            )?;
            out[0] = Some(to_string(&v)?)
        }
        "whycodes" => {
            let mut doc = old[0]
                .as_deref()
                .unwrap_or_default()
                .parse::<toml_edit::DocumentMut>()?;
            let mut t = toml_edit::Table::new();
            for (k, v) in [
                ("name", "OmniRoute"),
                ("model", model),
                ("base_url", base),
                ("api_key", key),
                ("api_backend", "openai"),
            ] {
                t[k] = toml_edit::value(v)
            }
            if !doc.contains_key("model") {
                doc["model"] = toml_edit::Item::Table(toml_edit::Table::new())
            }
            doc["model"]
                .as_table_like_mut()
                .ok_or_else(|| anyhow::anyhow!("model must be table"))?
                .insert("omniroute", toml_edit::Item::Table(t));
            out[0] = Some(doc.to_string())
        }
        _ => {
            return change(
                name,
                old,
                &json!({"baseUrl":base,"apiKey":key,"model":model}),
                port,
            );
        }
    }
    Ok(out)
}
fn yaml(old: &Option<String>) -> Result<Value> {
    let v: Value = from_str(
        old.as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("{}"),
    )?;
    ensure!(v.is_object(), "YAML mapping required");
    Ok(v)
}
fn omp_db(path: &Path, v: &Value, base: &str, delete: bool) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    ensure!(!path.is_symlink() && path.is_file(), "Invalid OMP database");
    let mut db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = db.transaction()?;
    tx.execute(
        "DELETE FROM auth_credentials WHERE provider='omniroute'",
        [],
    )?;
    if !delete {
        tx.execute("INSERT INTO auth_credentials(provider,credential_type,data,disabled_cause,identity_key,created_at,updated_at) VALUES('omniroute','api_key',?,NULL,NULL,unixepoch(),unixepoch())",[json!({"baseUrl":base,"apiKey":v["apiKey"].as_str().filter(|s|!s.is_empty()).unwrap_or("sk_omniroute")}).to_string()])?;
    }
    tx.commit()?;
    Ok(())
}
fn omp(
    files: &[PathBuf],
    new: &mut Files,
    read: bool,
    delete: bool,
    v: &Value,
    base: &str,
) -> Result<Value> {
    if read && !editors::executable("omp") && !files[0].with_file_name("agent.db").is_file() {
        return Ok(json!({"installed":false,"config":null,"message":"Oh My Pi is not installed"}));
    }
    let mut a = yaml(&new[0])?;
    let mut b = yaml(&new[1])?;
    ensure!(
        a["providers"].is_null() || a["providers"].is_object(),
        "Invalid providers"
    );
    ensure!(
        b["modelRoles"].is_null() || b["modelRoles"].is_object(),
        "Invalid roles"
    );
    let roles = |b: &Value| {
        b["modelRoles"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), json!(v.as_str()?.strip_prefix("omniroute/")?))))
            .collect::<BTreeMap<_, _>>()
    };
    let p = &a["providers"]["omniroute"];
    if read {
        return Ok(
            json!({"installed":true,"config":{"providers":{"omniroute":{"baseUrl":p["baseUrl"],"apiKey":p["apiKey"],"discovery":p["discovery"]["type"]}},"modelRoles":roles(&b)},"hasOmniRoute":p.is_object(),"configPath":files[0]}),
        );
    }
    let orig = b.clone();
    if delete {
        if let Some(map) = a["providers"].as_object_mut() {
            map.remove("omniroute");
        }
        if let Some(map) = b["modelRoles"].as_object_mut() {
            map.retain(|_, v| !v.as_str().is_some_and(|s| s.starts_with("omniroute/")))
        }
    } else {
        ensure!(v["baseUrl"].is_string(), "Missing baseUrl");
        a["providers"]["omniroute"] = json!({"baseUrl":base,"apiKey":v["apiKey"].as_str().filter(|s|!s.is_empty()).unwrap_or("sk_omniroute"),"api":"openai-completions","authHeader":true,"disableStrictTools":true,"discovery":{"type":"openai-models-list","injectV1":false}});
        for (k, x) in v["roles"].as_object().into_iter().flatten() {
            if let Some(model) = x.as_str().filter(|s| !s.is_empty()) {
                b["modelRoles"][k] = json!(format!("omniroute/{model}"))
            } else if roles(&b).contains_key(k) {
                b["modelRoles"].as_object_mut().unwrap().remove(k);
            }
        }
    }
    if !delete || new[0].is_some() {
        new[0] = Some(to_string(&a)?)
    }
    if orig != b {
        new[1] = Some(to_string(&b)?)
    }
    if delete {
        return Ok(json!({"success":true,"message":"OmniRoute removed from Oh My Pi"}));
    }
    let mut out = json!({"success":true,"message":"Oh My Pi settings applied! Run omp and all OmniRoute models appear under omniroute in /model.","configPath":files[0]});
    if v["roles"].is_object() {
        out["modelRoles"] = json!(roles(&b))
    }
    Ok(out)
}
fn hermes(files: &[PathBuf], new: &mut Files, read: bool, v: &Value, base: &str) -> Result<Value> {
    let mut a = yaml(&new[0])?;
    let mut meta = object(new[2].as_deref())?;
    if read {
        let mut r = json!({});
        for role in crate::billing::PUBLIC["hermesRoles"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let (block, field) = match role {
                "default" => (&a["model"], "default"),
                "delegation" => (&a["delegation"], "model"),
                _ => (&a["auxiliary"][role], "model"),
            };
            if let Some(model) = block[field].as_str().filter(|s| !s.is_empty()) {
                let mut entry = json!({"model":model});
                for key in ["provider", "base_url"] {
                    if let Some(v) = block.get(key) {
                        entry[key] = v.clone()
                    }
                }
                r[role] = entry;
            }
        }
        return Ok(json!({"success":true,"roles":r,"firstSetupAt":meta["firstSetupAt"]}));
    }
    ensure!(
        v["baseUrl"].is_string() && v["selections"].as_array().is_some_and(|a| !a.is_empty()),
        "Invalid role selections"
    );
    ensure!(
        a["custom_providers"].is_null() || a["custom_providers"].is_array(),
        "Invalid providers"
    );
    let mut providers = a["custom_providers"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut provider = providers
        .iter()
        .find(|x| x["name"] == "omniroute")
        .cloned()
        .unwrap_or_else(|| json!({"name":"omniroute"}));
    providers.retain(|x| x["name"] != "omniroute");
    provider.as_object_mut().unwrap().remove("api_key");
    provider["base_url"] = json!(base);
    provider["key_env"] = json!("OMNIROUTE_API_KEY");
    ensure!(
        provider["models"].is_null() || provider["models"].is_object(),
        "Invalid model mapping"
    );
    for x in v["selections"].as_array().unwrap() {
        let role = x["role"].as_str().unwrap_or_default();
        let model = x["model"].as_str().unwrap_or_default();
        ensure!(
            !model.is_empty()
                && !role.is_empty()
                && role.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
            "Invalid role"
        );
        provider["models"][model] = json!({});
        let obj = json!({"provider":"omniroute","model":model});
        match role {
            "default" => merge(
                &mut a,
                &["model"],
                json!({"provider":"omniroute","default":model}),
            )?,
            "delegation" => merge(&mut a, &["delegation"], obj)?,
            _ => merge(&mut a, &["auxiliary", role], obj)?,
        }
    }
    providers.push(provider);
    a["custom_providers"] = json!(providers);
    if let Some(m) = a["providers"].as_object_mut() {
        m.remove("omniroute");
    }
    let text = to_string(&a)?;
    if v["preview"] == true {
        return Ok(
            json!({"success":true,"preview":true,"yaml":redact(&text,v["apiKey"].as_str().filter(|s|!s.is_empty()).unwrap_or("___missing___")),"configPath":files[0]}),
        );
    }
    new[0] = Some(text);
    let raw = new[1].as_deref().unwrap_or_default();
    if let Some(key) = v["apiKey"].as_str().filter(|s| !s.is_empty()) {
        ensure!(
            key.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:/+=".contains(&b)),
            "Invalid key"
        );
        let mut lines = raw
            .lines()
            .filter(|s| !s.starts_with("OMNIROUTE_API_KEY="))
            .collect::<Vec<_>>();
        let line = format!("OMNIROUTE_API_KEY={key}");
        lines.push(&line);
        new[1] = Some(lines.join("\n") + "\n")
    } else {
        ensure!(
            raw.lines().any(|s| s
                .strip_prefix("OMNIROUTE_API_KEY=")
                .is_some_and(|s| !s.trim().is_empty())),
            "Missing key"
        )
    }
    if new[2].is_none() {
        meta["firstSetupAt"] = json!(chrono::Utc::now().to_rfc3339());
        new[2] = Some(meta.to_string())
    }
    Ok(
        json!({"success":true,"configPath":files[0],"message":format!("Hermes Agent config saved to {}",files[0].display())}),
    )
}
