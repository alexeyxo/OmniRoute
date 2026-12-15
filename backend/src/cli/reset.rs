use super::*;

// DELETE disconnects the tool. Restoring a whole backup here would undo
// unrelated edits and could reconnect a previously configured OmniRoute.
fn remove(obj: &mut Value, keys: &[&str]) {
    if let Some(fields) = obj.as_object_mut() {
        for key in keys {
            fields.remove(*key);
        }
    }
}

fn clear_key(file: &mut Option<String>, key: &str) -> Result<()> {
    let mut v = object(file.as_deref())?;
    if v.get(key).is_some() {
        remove(&mut v, &[key]);
        *file = if v == json!({}) {
            None
        } else {
            Some(serde_json::to_string_pretty(&v)?)
        };
    }
    Ok(())
}

// These clients share generic provider keys with unrelated services. Only
// reset a URL that belongs to this server or was configured by this dashboard.
pub(super) fn endpoint(tool: &str, files: &Files) -> Option<String> {
    let pointer = match tool {
        "claude" => "/env/ANTHROPIC_BASE_URL",
        "cline" => "/openAiBaseUrl",
        "kilo" => "/openai-compatible/baseUrl",
        _ => return None,
    };
    let data = object(files[0].as_deref()).ok()?;
    data.pointer(pointer)
        .or_else(|| {
            if tool == "kilo" {
                data.pointer("/openai-compatible/baseURL")
            } else {
                None
            }
        })?
        .as_str()
        .map(str::to_owned)
}

pub(super) fn disconnect(tool: &str, old: &Files) -> Result<Files> {
    let mut out = old.clone();
    let Some(raw) = old[0].as_deref() else {
        return Ok(out);
    };
    if tool == "codex" {
        let mut doc = raw.parse::<toml_edit::DocumentMut>()?;
        if doc.get("model_provider").and_then(|v| v.as_str()) == Some("omniroute") {
            doc.remove("model");
            doc.remove("model_provider");
            clear_key(&mut out[1], "OPENAI_API_KEY")?;
        }
        if let Some(providers) = doc
            .get_mut("model_providers")
            .and_then(|v| v.as_table_like_mut())
        {
            providers.remove("omniroute");
        }
        out[0] = Some(doc.to_string());
        return Ok(out);
    }
    let mut v = object(Some(raw))?;
    let before = v.clone();
    match tool {
        "claude" => {
            if let Some(env) = v.get_mut("env")
                && env.get("ANTHROPIC_BASE_URL").is_some()
            {
                remove(
                    env,
                    &[
                        "ANTHROPIC_BASE_URL",
                        "ANTHROPIC_AUTH_TOKEN",
                        "ANTHROPIC_DEFAULT_OPUS_MODEL",
                        "ANTHROPIC_DEFAULT_SONNET_MODEL",
                        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                    ],
                );
                if env == &json!({}) {
                    remove(&mut v, &["env"]);
                }
            }
        }
        "cline" => {
            if v["actModeApiProvider"] == "openai" && v.get("openAiBaseUrl").is_some() {
                remove(
                    &mut v,
                    &["openAiBaseUrl", "openAiModelId", "planModeOpenAiModelId"],
                );
                v["actModeApiProvider"] = json!("cline");
                v["planModeApiProvider"] = json!("cline");
                clear_key(&mut out[1], "openAiApiKey")?;
            }
        }
        "droid" => {
            if let Some(models) = v.get_mut("customModels").and_then(Value::as_array_mut) {
                models.retain(|m| m["id"] != "custom:OmniRoute-0");
                if models.is_empty() {
                    remove(&mut v, &["customModels"]);
                }
            }
        }
        "openclaw" => {
            if let Some(providers) = v.pointer_mut("/models/providers") {
                remove(providers, &["omniroute"]);
                if providers == &json!({}) {
                    remove(&mut v["models"], &["providers"]);
                }
            }
            if let Some(model) = v.pointer_mut("/agents/defaults/model")
                && model["primary"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("omniroute/"))
            {
                remove(model, &["primary"]);
            }
        }
        "kilo" => {
            remove(&mut v, &["omniroute"]);
            if endpoint(tool, old).is_some() {
                remove(&mut v, &["openai-compatible"]);
            }
        }
        _ => anyhow::bail!("Unknown tool"),
    }
    if v != before {
        out[0] = if v == json!({}) {
            None
        } else {
            Some(serde_json::to_string_pretty(&v)?)
        };
    }
    Ok(out)
}

#[test]
fn retains_other_settings() -> Result<()> {
    let config = json!({"customModels":[{"id":"custom:OmniRoute-0"},{"id":"mine"}],"other":true});
    let files = disconnect("droid", &vec![Some(config.to_string())])?;
    assert_eq!(
        object(files[0].as_deref())?,
        json!({"customModels":[{"id":"mine"}],"other":true})
    );
    assert_eq!(disconnect("droid", &files)?, files);
    let config =
        "model_provider = 'other'\nmodel = 'mine'\n[model_providers.omniroute]\nname='local'\n";
    let files = disconnect("codex", &vec![Some(config.to_owned()), Some("{}".into())])?;
    let doc = files[0].as_ref().unwrap();
    assert!(doc.contains("mine") && !doc.contains("omniroute"));
    assert_eq!(files[1].as_deref(), Some("{}"));
    Ok(())
}
