use super::*;
use engine::Engine;
use regex::Regex;
use std::collections::HashMap;
use structural::Input;

enum Meta {
    Shell(Option<String>),
    Native(String),
    Other,
}
fn meta(name: &Value, args: &Value) -> Meta {
    static SHELL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(bash|shell|terminal|run_command|execute_command|exec|command)\b")
            .unwrap()
    });
    if !SHELL.is_match(string(name)) {
        return Meta::Native(string(name).to_owned());
    }
    Meta::Shell(
        args["command"]
            .as_str()
            .or_else(|| args["cmd"].as_str())
            .map(str::to_owned),
    )
}
fn lookup(messages: &[Value]) -> HashMap<String, Meta> {
    let mut calls = HashMap::new();
    for m in messages.iter().filter(|m| m["role"] == "assistant") {
        for call in entries(&m["tool_calls"]) {
            let f = &call["function"];
            if let Some(id) = call["id"].as_str().filter(|s| !s.is_empty())
                && f.is_object()
            {
                let args =
                    serde_json::from_str::<Value>(string(&f["arguments"])).unwrap_or_default();
                calls.insert(id.to_owned(), meta(&f["name"], &args));
            }
        }
        for part in entries(&m["content"]) {
            if part["type"] == "tool_use"
                && let Some(id) = part["id"].as_str().filter(|s| !s.is_empty())
            {
                calls.insert(id.to_owned(), meta(&part["name"], &part["input"]));
            }
        }
    }
    calls
}
fn replace(engine: &Engine, slot: &mut Value, meta: &Meta, only_code: bool) {
    let Some(text) = slot.as_str().filter(|s| !s.is_empty()) else {
        return;
    };
    if only_code {
        static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)```.*?```").unwrap());
        let out = BLOCK.replace_all(text, |caps: &regex::Captures| {
            let result = engine.process(&caps[0], None, Input::Other);
            if result["compressed"] == true {
                string(&result["text"]).to_owned()
            } else {
                caps[0].to_string()
            }
        });
        if let std::borrow::Cow::Owned(out) = out {
            *slot = Value::String(out)
        }
    } else {
        let (command, input) = match meta {
            Meta::Shell(cmd) => (cmd.as_deref(), Input::Shell),
            Meta::Native(name) => (None, Input::Native(name)),
            Meta::Other => (None, Input::Other),
        };
        let mut result = engine.process(text, command, input);
        if result["compressed"] == true {
            *slot = result["text"].take()
        }
    }
}
fn content(engine: &Engine, slot: &mut Value, meta: &Meta, only_code: bool) {
    if let Some(blocks) = slot.as_array_mut() {
        for block in blocks {
            if block["cache_control"].is_null()
                && (block.get("type").is_none()
                    || matches!(block["type"].as_str(), Some("text" | "input_text")))
                && block["text"].is_string()
            {
                replace(engine, &mut block["text"], meta, only_code);
            }
        }
    } else {
        replace(engine, slot, meta, only_code)
    }
}
fn rewrite(engine: &Engine, body: &mut Value) {
    let cfg = engine.config;
    let tools = cfg["applyToToolResults"] == true;
    let assistant = cfg["applyToAssistantMessages"] == true;
    let code = cfg["applyToCodeBlocks"] == true;
    let unknown = Meta::Shell(None);
    let other = Meta::Other;
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        let calls = lookup(messages);
        for m in messages {
            if !m["cache_control"].is_null() || m.get("content").is_none() {
                continue;
            }
            if tools
                && entries(&m["content"])
                    .iter()
                    .any(|p| p["type"] == "tool_result")
            {
                for block in m["content"].as_array_mut().unwrap() {
                    if block["type"] != "tool_result"
                        || block["is_error"] == true
                        || !block["cache_control"].is_null()
                        || block.get("content").is_none()
                    {
                        continue;
                    }
                    let meta = calls.get(string(&block["tool_use_id"])).unwrap_or(&unknown);
                    content(engine, &mut block["content"], meta, false);
                }
                continue;
            }
            let tool = m["role"] == "tool";
            if !tool && m["role"] != "assistant" {
                continue;
            }
            let allowed = if tool { tools } else { assistant };
            if !allowed && (!code || !m["content"].to_string().contains("```")) {
                continue;
            }
            let meta = if tool {
                calls.get(string(&m["tool_call_id"])).unwrap_or(&unknown)
            } else {
                &other
            };
            content(
                engine,
                &mut m["content"],
                meta,
                code && !tools && !assistant,
            );
        }
    } else if tools && let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in items {
            if matches!(
                string(&item["type"]),
                "function_call_output"
                    | "custom_tool_call_output"
                    | "local_shell_call_output"
                    | "apply_patch_call_output"
            ) && item["cache_control"].is_null()
            {
                let key = if item["output"].is_null() {
                    "content"
                } else {
                    "output"
                };
                let meta = if item["type"] == "local_shell_call_output" {
                    &unknown
                } else {
                    &other
                };
                if let Some(slot) = item.get_mut(key) {
                    content(engine, slot, meta, false)
                }
            }
        }
    }
}
fn excluded(config: &Value, provider: &str, model: &str) -> bool {
    let model = model.trim().to_lowercase();
    let full = format!("{}/{model}", provider.trim().to_lowercase());
    entries(&config["exclusions"]).iter().take(200).any(|p| {
        let s = string(p).trim().to_lowercase();
        let regex = regex::escape(&s).replace(r"\*", ".*");
        !s.is_empty()
            && Regex::new(&format!("^{regex}$"))
                .is_ok_and(|re| re.is_match(&model) || re.is_match(&full))
    })
}
enum Step {
    Rtk(Value),
    Ccr(Value),
}
fn selected(
    db: &Connection,
    settings: &Value,
    header: &str,
    provider: &str,
    model: &str,
    estimate: usize,
) -> Result<Vec<Step>> {
    if settings["enabled"] != true || excluded(settings, provider, model) {
        return Ok(vec![]);
    }
    let enabled = |id: &str| settings["engines"][id]["enabled"] == true;
    let explicit = |id: &str| json!({"engine":id,"intensity":settings["engines"][id]["level"]});
    let steps = if let Some(id) = header.strip_prefix("engine:") {
        let id = id.trim();
        if !enabled(id) {
            return Ok(vec![]);
        }
        vec![json!({"engine":id})]
    } else {
        let active = if header == "allow-lossy" {
            string(&settings["activeComboId"])
        } else {
            header
        };
        let profile = if active.is_empty() {
            None
        } else {
            combos(db, None)?.into_iter().find(|c| {
                string(&c["id"]).eq_ignore_ascii_case(active)
                    || string(&c["name"]).eq_ignore_ascii_case(active)
            })
        };
        let threshold = settings["autoTriggerTokens"].as_u64().unwrap_or_default() as usize;
        if let Some(profile) = profile {
            entries(&profile["pipeline"]).to_vec()
        } else if header != "allow-lossy" {
            return Ok(vec![]);
        } else if threshold > 0 && estimate >= threshold {
            if settings["autoTriggerMode"] == "stacked" {
                entries(&settings["stackedPipeline"]).to_vec()
            } else {
                vec![json!({"engine":settings["autoTriggerMode"]})]
            }
        } else if settings["enginesExplicit"] == true {
            // Stack priorities in engineCatalog.ts are 4 (CCR) and 10 (RTK).
            ["ccr", "rtk"]
                .into_iter()
                .filter(|id| enabled(id))
                .map(explicit)
                .collect()
        } else if settings["defaultMode"] == "stacked" {
            entries(&settings["stackedPipeline"]).to_vec()
        } else {
            vec![json!({"engine":settings["defaultMode"]})]
        }
    };
    let mut result = vec![];
    for step in steps {
        if step["config"]["enabled"] == false {
            continue;
        }
        let id = string(&step["engine"]);
        let mut cfg = match id {
            "ccr" => settings["ccr"].clone(),
            "rtk" => settings["rtkConfig"].clone(),
            _ => continue,
        };
        if step["config"].is_object() {
            merge(&mut cfg, &step["config"])
        }
        if id == "ccr" {
            result.push(Step::Ccr(cfg));
        } else {
            if let Some(level) = step["intensity"].as_str() {
                cfg["intensity"] = json!(level)
            }
            result.push(Step::Rtk(normalize(&cfg)));
        }
    }
    Ok(result)
}

// Lossy engines are opt-in per request. Do no database or filesystem work
// on the default chat path. Resolve exclusions per target on failover.
pub(crate) async fn apply(
    app: &App,
    body: Value,
    header: &str,
    provider: &str,
    model: &str,
    principal: Option<&str>,
    no_log: bool,
) -> Value {
    let Some(server) = &app.server else {
        return body;
    };
    if matches!(header, "" | "off" | "default" | "safe")
        || (!body["messages"].is_array() && !body["input"].is_array() && !body["input"].is_string())
    {
        return body;
    }
    let (provider, model, header) = (provider.to_owned(), model.to_owned(), header.to_owned());
    let estimate = body
        .get("messages")
        .unwrap_or(&body["input"])
        .to_string()
        .encode_utf16()
        .count()
        .div_ceil(4);
    let Ok((steps, flag, settings)) = app
        .store
        .run(move |db| {
            let settings = read_config(db, "defaults")?;
            let steps = selected(db, &settings, &header, &provider, &model, estimate)?;
            let flag = steps
                .iter()
                .any(|step| matches!(step,Step::Rtk(cfg) if structural::may_run(cfg)))
                && crate::flags::disabled_by_default(db, structural::FLAG)?;
            Ok((steps, flag, settings))
        })
        .await
    else {
        return body;
    };
    let has_ccr = steps.iter().any(|step| matches!(step, Step::Ccr(_)));
    let memo = principal
        .filter(|id| {
            !has_ccr
                && steps.len() == 1
                && settings["memoizeCompressionResults"] == true
                && !id.is_empty()
                && !no_log
        })
        .map(|id| (server.compression_memo.clone(), id.to_owned()));
    let mut body = body;
    for step in steps {
        match step {
            Step::Ccr(cfg) => {
                if !no_log {
                    ccr::apply(app, &mut body, &cfg, principal.unwrap_or(ccr::ANON)).await;
                }
            }
            Step::Rtk(mut cfg) => {
                if no_log {
                    cfg["rawOutputRetention"] = json!("never")
                }
                let data = server.data.clone();
                let mut modified = body.clone();
                let memo = memo
                    .clone()
                    .map(|(store, id)| (store, id, settings.clone()));
                body = tokio::task::spawn_blocking(move || {
                    let apply = |body: &mut Value| rewrite(&Engine::new(&data, &cfg, flag), body);
                    if let Some((memo, principal, settings)) = memo {
                        memo.run(&principal, (&settings, &cfg), flag, &mut modified, apply);
                    } else {
                        apply(&mut modified)
                    }
                    modified
                })
                .await
                .unwrap_or(body);
            }
        }
    }
    if has_ccr && !no_log {
        ccr::annotate(&mut body);
    }
    body
}
