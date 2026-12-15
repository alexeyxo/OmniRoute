//! Per-tool edits run under the same file lock as backup and restore.
use super::*;
use toml_edit::{DocumentMut, value};

fn remove(v: &mut Value, key: &str) {
    if let Some(o) = v.as_object_mut() {
        o.remove(key);
    }
}
fn info(tool: &str, files: &[PathBuf], old: &Files) -> Result<Value> {
    let cmd = if tool == "grok-build" { "grok" } else { tool };
    let found = editors::executable(cmd);
    let configured = old[0].is_some() && matches!(tool, "qwen" | "grok-build" | "letta");
    let mut v = json!({"installed":found||configured,"runnable":found,"command":cmd,"commandPath":found.then_some(cmd),"runtimeMode":"auto","reason":if found{None}else if configured{Some("settings_found_binary_unresolved")}else{Some("not_found")}});
    let raw = old[0].as_deref();
    match tool {
        "letta" => {
            if !found && !configured {
                return Ok(
                    json!({"installed":false,"config":null,"message":"Letta CLI is not installed"}),
                );
            }
            let settings = object(raw)?;
            let auth = object(old[1].as_deref())?;
            let p = &auth["providers"]["lmstudio"];
            let managed = p["omnirouteManaged"] == true;
            return Ok(
                json!({"installed":true,"config":{"providers":{"lmstudio":{"base_url":p["base_url"]}}},"configPath":files[1],"letta":{"baseURL":p["base_url"]},"lmstudioConflict":!p.is_null()&&!managed,"hasOmniRoute":managed,"backendMode":settings["preferredBackendMode"].as_str().unwrap_or("api")}),
            );
        }
        "pi" => {
            v["modelsPath"] = json!(files[0]);
            v["providers"] = Value::Null;
            v["hasOmniRoute"] = json!(false);
            if !found {
                v["message"] = "Pi CLI is not installed".into()
            } else {
                let mut providers = object(raw)?["providers"].clone();
                if let Some(map) = providers.as_object_mut() {
                    for p in map.values_mut() {
                        remove(p, "apiKey");
                        remove(p, "headers");
                    }
                }
                v["hasOmniRoute"] = json!(providers["omniroute"]["omnirouteManaged"] == true);
                v["providers"] = providers;
            }
        }
        "qwen" => {
            let mut settings = object(raw)?;
            let mut has = false;
            if let Some(map) = settings
                .get_mut("modelProviders")
                .and_then(Value::as_object_mut)
            {
                for a in map.values_mut() {
                    if let Some(items) = a.as_array_mut() {
                        for item in items {
                            has |= item["envKey"] == "OMNIROUTE_API_KEY";
                            remove(item, "apiKey");
                        }
                    }
                }
            }
            v["settings"] = settings;
            v["settingsPath"] = json!(files[0]);
            v["envPath"] = json!(files[1]);
            v["requiresBinary"] = true.into();
            v["hasOmniRoute"] = has.into();
        }
        "whycodes" => {
            let doc = raw.unwrap_or_default().parse::<DocumentMut>()?;
            v["settingsPath"] = json!(files[0]);
            v["content"] = if raw.is_none() {
                Value::Null
            } else {
                redact(&doc).into()
            };
            v["hasOmniRoute"] = doc
                .get("providers")
                .and_then(|p| p.get("omniroute"))
                .is_some()
                .into()
        }
        _ => {
            let doc = raw.unwrap_or_default().parse::<DocumentMut>()?;
            let model = doc.get("model").and_then(|m| m.get("omniroute"));
            let slots = json!({"general-purpose":null,"explore":null,"plan":null});
            let config = json!({"model":model.map(|m|json!({"model":m.get("model").and_then(|x|x.as_str()),"name":m.get("name").and_then(|x|x.as_str()),"base_url":m.get("base_url").and_then(|x|x.as_str()),"api_backend":m.get("api_backend").and_then(|x|x.as_str()),"context_window":m.get("context_window").and_then(|x|x.as_integer())})),"default":doc.get("models").and_then(|m|m.get("default")).and_then(|m|m.as_str()),"subagentModels":slots,"subagentMappings":slots});
            v["config"] = config.clone();
            v["settings"] = config;
            v["configPath"] = json!(files[0]);
            v["requiresBinary"] = true.into();
            v["hasOmniRoute"] = json!(model.is_some());
            v["apiKeyConfigured"] = json!(model.and_then(|m| m.get("api_key")).is_some());
        }
    }
    Ok(v)
}
fn redact(doc: &DocumentMut) -> String {
    fn scrub(t: &mut dyn toml_edit::TableLike) {
        for (k, item) in t.iter_mut() {
            if matches!(k.get(), "api_key" | "token" | "password" | "secret") {
                *item = value("$OMNIROUTE_API_KEY")
            } else if let Some(child) = item.as_table_like_mut() {
                scrub(child)
            }
        }
    }
    let mut copy = doc.clone();
    scrub(copy.as_table_mut());
    copy.to_string()
}
fn pretty(v: &Value) -> Result<Option<String>> {
    Ok(Some(serde_json::to_string_pretty(v)?))
}
fn conflict() -> Value {
    json!({"error":{"message":"The existing provider is not managed by OmniRoute"}})
}
pub(super) fn configure(
    tool: &str,
    files: &[PathBuf],
    method: &Method,
    data: &Value,
    dir: &Path,
    secret: &Secrets,
) -> Result<Value> {
    let old: Files = files.iter().map(|f| read(f)).collect::<Result<_>>()?;
    if *method == Method::GET || *method == Method::HEAD {
        return info(tool, files, &old);
    }
    let delete = *method == Method::DELETE;
    let raw = old[0].as_deref();
    let model = data["model"].as_str().unwrap_or_default();
    let key = data["apiKey"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("sk_omniroute");
    let base = data["baseUrl"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('/');
    let url = if base.ends_with("/v1") {
        base.to_owned()
    } else {
        format!("{base}/v1")
    };
    if !delete {
        ensure!(
            !key.contains(['\r', '\n'])
                && reqwest::Url::parse(&url).is_ok_and(|u| matches!(u.scheme(), "http" | "https")
                    && u.host().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()),
            "Invalid settings"
        )
    }
    let mut new = old.clone();
    let result = match tool {
        "pi" => {
            let mut v = object(raw)?;
            let p = &v["providers"]["omniroute"];
            if !p.is_null() && p["omnirouteManaged"] != true {
                return Ok(conflict());
            }
            if delete {
                if !p.is_null() {
                    remove(&mut v["providers"], "omniroute")
                }
            } else {
                merge(
                    &mut v,
                    &["providers"],
                    json!({"omniroute":{"baseUrl":url,"api":"openai-completions","apiKey":key,"omnirouteManaged":true,"models":[{"id":model,"name":model}]}}),
                )?
            }
            if raw.is_some() || !delete {
                new[0] = pretty(&v)?
            }
            if delete {
                json!({"success":true,"message":if raw.is_some(){"Pi OmniRoute settings removed"}else{"No config file to reset"}})
            } else {
                json!({"success":true,"message":"Pi settings applied successfully!","configPath":files[0]})
            }
        }
        "qwen" => {
            let mut v = object(raw)?;
            let mut providers = match &v["modelProviders"]["openai"] {
                Value::Null => vec![],
                Value::Array(a) => a.clone(),
                _ => anyhow::bail!("Invalid provider list"),
            };
            let selected = providers
                .iter()
                .any(|p| p["envKey"] == "OMNIROUTE_API_KEY" && p["id"] == v["model"]["name"]);
            providers.retain(|p| p["envKey"] != "OMNIROUTE_API_KEY");
            let mut env: Vec<String> = old[1]
                .as_deref()
                .unwrap_or_default()
                .lines()
                .filter(|s| !s.trim_start().starts_with("OMNIROUTE_API_KEY="))
                .map(str::to_owned)
                .collect();
            if delete {
                if selected {
                    remove(&mut v, "model");
                    if v["security"]["auth"]["selectedType"] == "openai" {
                        remove(&mut v["security"]["auth"], "selectedType")
                    }
                }
            } else {
                ensure!(
                    key.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.:/+=".contains(&b)),
                    "Invalid env key"
                );
                env.push(format!("OMNIROUTE_API_KEY={key}"));
                providers.push(json!({"id":model,"name":format!("{model} (OmniRoute)"),"envKey":"OMNIROUTE_API_KEY","baseUrl":url}));
                merge(
                    &mut v,
                    &["security", "auth"],
                    json!({"selectedType":"openai"}),
                )?;
                merge(&mut v, &["model"], json!({"name":model,"baseUrl":url}))?;
            }
            if raw.is_some() || !delete {
                merge(&mut v, &["modelProviders"], json!({"openai":providers}))?;
                new[0] = pretty(&v)?
            }
            if old[1].is_some() || !delete {
                new[1] = Some(env.join("\n") + "\n")
            }
            if delete {
                json!({"success":true,"message":"OmniRoute settings removed from Qwen Code"})
            } else {
                json!({"success":true,"message":"Qwen Code now routes through OmniRoute","settingsPath":files[0],"envPath":files[1]})
            }
        }
        "grok-build" => {
            let raw = raw.unwrap_or_default();
            let mut doc = raw.parse::<DocumentMut>()?;
            if doc.get("model").and_then(|m| m.get("omniroute")).is_some()
                && !raw.contains("# omniroute-managed = \"true\"")
            {
                return Ok(conflict());
            }
            let previous = raw
                .lines()
                .find_map(|l| l.strip_prefix("# omniroute-prev-default = "))
                .and_then(|x| serde_json::from_str::<String>(x).ok())
                .or_else(|| {
                    doc.get("models")?
                        .get("default")?
                        .as_str()
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "__omniroute_unset__".to_owned());
            if let Some(t) = doc.get_mut("model").and_then(|m| m.as_table_like_mut()) {
                t.remove("omniroute");
            }
            if delete {
                if let Some(t) = doc.get_mut("models").and_then(|m| m.as_table_like_mut())
                    && t.get("default").and_then(|s| s.as_str()) == Some("omniroute")
                {
                    if previous == "__omniroute_unset__" {
                        t.remove("default");
                    } else {
                        t.insert("default", value(previous));
                    }
                }
                if old[0].is_some() {
                    new[0] = Some(
                        doc.to_string()
                            .lines()
                            .filter(|l| !l.starts_with("# omniroute-prev-default = "))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                }
                json!({"success":true,"message":"OmniRoute model slots removed from Grok Build"})
            } else {
                for name in ["model", "models"] {
                    if let Some(t) = doc.get(name) {
                        ensure!(t.is_table(), "Invalid Grok table")
                    }
                }
                let slot = &mut doc["model"]["omniroute"];
                *slot = toml_edit::Item::Table(toml_edit::Table::new());
                slot["model"] = value(model);
                slot["model"]
                    .as_value_mut()
                    .unwrap()
                    .decor_mut()
                    .set_prefix(" ");

                slot.as_table_mut()
                    .unwrap()
                    .key_mut("model")
                    .unwrap()
                    .leaf_decor_mut()
                    .set_prefix("# omniroute-managed = \"true\"\n");
                slot["base_url"] = value(url);
                slot["name"] = value("OmniRoute");
                slot["description"] = value("Routed via OmniRoute gateway");
                slot["api_backend"] = value("chat_completions");
                slot["api_key"] = value(key);
                slot["context_window"] = value(200000);
                doc["models"]["default"] = value("omniroute");
                let s = doc.to_string();
                new[0] = Some(if s.contains("# omniroute-prev-default = ") {
                    s
                } else {
                    format!("# omniroute-prev-default = {}\n\n{s}", json!(previous))
                });
                json!({"success":true,"message":"Grok Build settings applied successfully!","configPath":files[0],"modelSlot":"omniroute"})
            }
        }
        "whycodes" => {
            let mut doc = raw.unwrap_or_default().parse::<DocumentMut>()?;
            ensure!(
                doc.get("providers").is_none_or(|v| v.is_table())
                    && doc
                        .get("providers")
                        .and_then(|v| v.get("omniroute"))
                        .is_none_or(|v| v.is_table())
                    && doc.get("default_model").is_none_or(|v| v.is_table()),
                "Invalid WhyCodes tables"
            );
            let slot = &mut doc["providers"]["omniroute"];
            *slot = if slot.is_none() {
                toml_edit::Item::Table(toml_edit::Table::new())
            } else {
                slot.clone()
            };
            slot["name"] = value("omniroute");
            slot["base_url"] = value(url);
            slot["api_key"] = value(key);
            if !model.is_empty() {
                doc["default_model"]["provider_id"] = value("omniroute");
                doc["default_model"]["model_id"] = value(model);
                doc["default_model"]["supports_tools"] = value(true)
            }
            if data["dryRun"] == true {
                return Ok(json!({"dryRun":true,"configPath":files[0],"content":redact(&doc)}));
            }
            new[0] = Some(doc.to_string());
            json!({"success":true,"message":"WhyCodes config written","configPath":files[0],"content":redact(&doc)})
        }
        _ => {
            let mut settings = object(raw)?;
            let mut auth = object(old[1].as_deref())?;
            let existing = &auth["providers"]["lmstudio"];
            let own = existing["omnirouteManaged"] == true;
            if !existing.is_null() && !own && (delete || data["overwrite"] != true) {
                return Ok(conflict());
            }
            if delete {
                let restore = own && old[2].is_some();
                if own {
                    if restore {
                        auth["providers"]["lmstudio"] = object(old[2].as_deref())?;
                        new[2] = None
                    } else {
                        remove(&mut auth["providers"], "lmstudio")
                    }
                    if settings["preferredBackendMode"] == "local" {
                        settings["preferredBackendMode"] = "api".into()
                    }
                    new[0] = pretty(&settings)?;
                    new[1] = pretty(&auth)?;
                }
                json!({"success":true,"message":if restore{"OmniRoute config removed. Your original LM Studio provider has been restored. Restart Letta CLI to take effect."}else{"OmniRoute config removed. Restart Letta CLI to take effect."},"needsRestart":true})
            } else {
                if !existing.is_null() && !own {
                    new[2] = pretty(existing)?
                }
                settings["preferredBackendMode"] = "local".into();
                let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                let created = existing["created_at"].as_str().unwrap_or(&now).to_owned();
                if old[1].is_none() {
                    auth["version"] = 1.into()
                }
                merge(
                    &mut auth,
                    &["providers"],
                    json!({"lmstudio":{"id":"local-provider-lmstudio","name":"lmstudio","provider_type":"lmstudio_openai","provider_category":"byok","auth":{"type":"api","key":key},"base_url":url,"created_at":created,"updated_at":now,"omnirouteManaged":true}}),
                )?;
                new[0] = pretty(&settings)?;
                new[1] = pretty(&auth)?;
                json!({"success":true,"message":"Settings applied. Restart Letta CLI, then use /model to select a OmniRoute model.","needsRestart":true})
            }
        }
    };
    if old != new {
        backup(
            dir,
            secret,
            tool,
            "Before configuration change",
            &old,
            Some(&new),
        )?;
        apply(files, &old, &new)?
    }
    Ok(result)
}
