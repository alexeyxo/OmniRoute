use super::*;
use std::collections::HashSet;
static META: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../assets/editor-catalog.json"))
        .expect("editor catalog")
});
// Keep unknown custom models consistent with heuristicReasoning in modelCapabilities.ts.
fn supports_reasoning(id: &str, meta: &Value) -> bool {
    meta["reasoning"].as_bool().unwrap_or_else(|| {
        let normalized = id.to_ascii_lowercase();
        ![
            "antigravity/tab_",
            "whisper",
            "tts-1",
            "gpt-4o-mini-tts",
            "moderation",
            "eleven_multilingual",
            "eleven_turbo",
            "seedance",
            "/veo",
            "veo-",
            "rerank",
            "embedding",
            "dall-e",
            "flux-",
            "stable-diffusion",
            "llama-3.3-70b-versatile",
            "llama-4-scout-17b-16e-instruct",
            "groq/compound",
        ]
        .iter()
        .any(|s| normalized.contains(s))
    })
}
fn describe(
    row: &Value,
    all: &[Value],
    stack: &mut HashSet<String>,
    remaining: &mut usize,
) -> (bool, bool) {
    let name = row["name"].as_str().unwrap_or_default();
    if *remaining == 0 || stack.len() >= 32 || !stack.insert(name.into()) {
        return (false, false);
    }
    *remaining -= 1;
    let mut caps = None;
    for step in row["models"].as_array().into_iter().flatten() {
        let pair = match step["kind"].as_str() {
            Some("model") => {
                let id = step["model"].as_str().unwrap_or_default();
                let meta = &META["models"][id];
                (meta["vision"] == true, supports_reasoning(id, meta))
            }
            Some("combo-ref") => all
                .iter()
                .find(|c| c["name"] == step["comboName"])
                .map_or((false, false), |c| describe(c, all, stack, remaining)),
            _ => continue,
        };
        let (v, r) = caps.unwrap_or((true, true));
        caps = Some((v && pair.0, r && pair.1));
        if caps == Some((false, false)) {
            break;
        }
    }
    stack.remove(name);
    caps.unwrap_or_default()
}
fn project(row: &Value, all: &[Value]) -> Option<Value> {
    let name = row["name"].as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let steps: Vec<_> = row["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(public_step)
        .collect();
    let mut remaining = routing::MAX_EXPANDED_TARGETS;
    let (vision, reasoning) = describe(row, all, &mut HashSet::new(), &mut remaining);
    let mut info = json!({
      "name":name,"strategy":row["strategy"].as_str().unwrap_or("priority"),"models":steps,
      "capabilities":{"multimodal":vision,"reasoning":reasoning,"caching":row["context_cache_protection"]==true}
    });
    if row["description"].as_str().is_some_and(|s| !s.is_empty()) {
        info["description"] = row["description"].clone()
    }
    Some(info)
}
fn public_step(s: &Value) -> Option<Value> {
    match s["kind"].as_str()? {
        "combo-ref" => Some(json!({"kind":"combo-ref","comboName":s["comboName"].as_str()?})),
        "model" => {
            let id = s["model"].as_str()?;
            let mut result = json!({"kind":"model","model":id,"supportsVision":META["models"][id]["vision"],"accountPinned":s["connectionId"].as_str().is_some_and(|s|!s.is_empty())});
            if s["providerId"].as_str().is_some_and(|s| !s.is_empty()) {
                result["providerId"] = s["providerId"].clone()
            }
            Some(result)
        }
        _ => None,
    }
}
pub(super) async fn combos(State(app): State<App>, req: Request) -> Response {
    let policy = req.extensions().get::<keys::Policy>();
    let rows = match app.store.run(admin::normalized_combos).await {
        Ok(rows) => rows,
        Err(e) => return internal(e),
    };
    let data: Vec<_> = rows
        .iter()
        .filter(|r| {
            policy.is_none_or(|p| {
                p.restrictions.visible(true)
                    && p.allows_combo(r["name"].as_str().unwrap_or_default())
            })
        })
        .filter_map(|c| project(c, &rows))
        .collect();
    let mut out = json!({"object":"list","data":data});
    if req.uri().path().starts_with(ROOT) {
        out["combos"] = data.into()
    }
    ([(header::CACHE_CONTROL, "no-store")], Json(out)).into_response()
}
fn entries(rows: Vec<Value>, raw: bool, base: &str) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut result = vec![];
    for row in rows {
        let id = row["id"].as_str().unwrap_or_default();
        if id.is_empty()
            || (row["owned_by"] == "combo" && !(id == "auto" || id.starts_with("auto/")))
            || row["type"].as_str().is_some_and(|kind| kind != "chat")
            || row["parent"].as_str().is_some_and(|s| !s.is_empty())
        {
            continue;
        }
        let meta = &META["models"][id];
        let mut fallback = vec![
            json!({"id":id,"name":row["root"].as_str().unwrap_or(id),"family":id.rsplit('/').next()}),
        ];
        if raw
            && meta.is_null()
            && supports_reasoning(id, meta)
            && !id.rsplit_once('-').is_some_and(|(_, suffix)| {
                matches!(suffix, "low" | "medium" | "high" | "xhigh" | "none")
            })
        {
            for effort in ["low", "medium", "high", "xhigh"] {
                let variant = format!("{id}-{effort}");
                fallback.push(json!({"id":variant,"name":variant,"family":id.rsplit('/').next()}));
            }
        }
        for variant in meta[if raw { "raw" } else { "grouped" }]
            .as_array()
            .map_or(fallback.as_slice(), Vec::as_slice)
        {
            let key = if raw
                || variant["id"]
                    .as_str()
                    .is_some_and(|s| s.contains("__tier_"))
            {
                &variant["id"]
            } else {
                variant.get("group").unwrap_or(&variant["id"])
            };
            if !seen.insert(key.to_string()) {
                continue;
            }
            let mut item = row.clone();
            item["id"] = variant["id"].clone();
            item["name"] = variant["name"].clone();
            if !raw {
                let tail = variant["endpoint"]
                    .as_str()
                    .unwrap_or("/chat/completions#models.ai.azure.com");
                item["url"] = format!("{base}{tail}").into();
                if !variant["family"].is_null() {
                    item["family"] = variant["family"].clone()
                }
                item["vision"] = false.into();
                item["toolCalling"] = true.into();
                if let Some(i) = variant["profile"].as_u64()
                    && let Some(map) = META["profiles"][i as usize].as_object()
                {
                    item.as_object_mut().unwrap().extend(map.clone());
                    if item["configSchema"].is_object() {
                        item["configurationSchema"] = item["configSchema"].clone()
                    }
                }
                if item["maxInputTokens"].is_null() && row["context_length"].is_number() {
                    item["maxInputTokens"] = row["context_length"].clone()
                }
            }
            result.push(item);
        }
    }
    result
}
fn combo_catalog(rows: Vec<Value>, host: &str, path: &str) -> Vec<Value> {
    let base = path.trim_end_matches('/');
    rows.into_iter()
        .filter(|row| row["owned_by"] == "combo")
        .map(|mut row| {
            let id = row["id"].clone();
            row["name"] = id.clone();
            row["family"] = id;
            row["toolCalling"] = (row["capabilities"]["tool_calling"] == true).into();
            row["vision"] = (row["capabilities"]["vision"] == true).into();
            let target = if row["capabilities"]["reasoning"] == true {
                "responses"
            } else {
                "chat/completions"
            };
            row["url"] = format!("http://{host}{base}/{target}#models.ai.azure.com").into();
            for (from, to) in [
                ("context_length", "maxInputTokens"),
                ("max_input_tokens", "maxInputTokens"),
                ("max_output_tokens", "maxOutputTokens"),
            ] {
                if row[from].is_number() {
                    row[to] = row[from].clone()
                }
            }
            row
        })
        .collect()
}
fn ollama(m: &Value, show: bool) -> Value {
    let id = m["id"].as_str().unwrap_or_default();
    let family = m["family"]
        .as_str()
        .or_else(|| id.rsplit('/').next())
        .unwrap_or(id);
    let mut details = json!({"format":"openai","family":family,"parameter_size":"unknown","quantization_level":"dynamic"});
    let mut result = if show {
        details["parent_model"] = m["root"].clone();
        details["families"] = json!([family]);
        let mut caps = vec!["completion"];
        if m["vision"] == true {
            caps.push("vision")
        }
        if m["toolCalling"] == true {
            caps.push("tools")
        }
        let mut info = json!({"general.architecture":m["owned_by"],"general.basename":m["name"]});
        if m["context_length"].is_number() {
            info["context_length"] = m["context_length"].clone()
        }
        json!({"model":id,"remote_model":m["name"],"license":"proprietary","modelfile":format!("FROM {id}"),"parameters":"","template":"","model_info":info,"capabilities":caps})
    } else {
        if let Some(n) = m["context_length"].as_u64().filter(|n| *n > 0) {
            details["parameter_size"] = format!("{n} ctx").into()
        }
        json!({"name":id,"model":id,"modified_at":"2026-01-01T00:00:00Z","size":0,"digest":format!("omniroute:{id}")})
    };
    for k in [
        "supportsReasoningEffort",
        "supportedReasoningEfforts",
        "defaultReasoningEffort",
        "configurationSchema",
        "configSchema",
    ] {
        if !m[k].is_null() {
            details[k] = m[k].clone();
            result[k] = m[k].clone()
        }
    }
    if m["owned_by"] == "combo" {
        details["format"] = "omniroute-combo".into();
        if !show {
            result["digest"] = format!("omniroute:combo:{id}").into()
        } else {
            if let Some(n) = m["context_length"].as_u64() {
                details["parameter_size"] = format!("{n} ctx").into();
                result["model_info"]["combo.context_length"] = n.into();
            }
            if m["capabilities"]["reasoning"] == true || m["capabilities"]["thinking"] == true {
                result["capabilities"]
                    .as_array_mut()
                    .unwrap()
                    .push("thinking".into());
            }
        }
    }
    result["details"] = details;
    result
}
pub(super) async fn list(State(app): State<App>, req: Request) -> Response {
    let path = req.uri().path();
    let raw = path.starts_with("/api/v1/vscode/raw/");
    let combo_only = path.starts_with("/api/v1/vscode/combos/");
    let slug = parts(path).map_or("", |(_, slug)| slug);
    let tags = slug == "api/tags";
    let show = req.method() == Method::POST && slug == "api/show";
    if combo_only && req.method() == Method::POST && !show {
        return (
            StatusCode::NOT_FOUND,
            CORS,
            Json(json!({"error":"Not found"})),
        )
            .into_response();
    }
    if combo_only && slug == "api/version" {
        return (CORS, Json(json!({"version":"0.6.4"}))).into_response();
    }
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|s| s.to_str().ok())
        .unwrap_or("localhost");
    let base = format!(
        "http://{host}{}",
        path.strip_suffix("/models").unwrap_or(path)
    );
    let s = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let rows = visible_models(&s, req.extensions().get::<keys::Policy>());
    let models = if combo_only {
        combo_catalog(rows, host, path)
    } else {
        entries(rows, raw, &base)
    };
    if show {
        let body = to_bytes(req.into_body(), 1024 * 1024)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_default();
        let Some(name) = body["name"]
            .as_str()
            .or_else(|| body["model"].as_str())
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            return (
                StatusCode::BAD_REQUEST,
                CORS,
                Json(json!({"error":"Model name is required"})),
            )
                .into_response();
        };
        if let Some(m) = models
            .iter()
            .find(|m| m["id"] == name || m["root"] == name || m["name"] == name)
        {
            return (CORS, Json(ollama(m, true))).into_response();
        }
        return (
            StatusCode::NOT_FOUND,
            CORS,
            Json(json!({"error":format!("Model not found: {name}")})),
        )
            .into_response();
    }
    if tags {
        return (
            CORS,
            Json(json!({"models":models.iter().map(|m|ollama(m,false)).collect::<Vec<_>>()})),
        )
            .into_response();
    }
    if combo_only {
        return (
            CORS,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"object":"list","data":models})),
        )
            .into_response();
    }
    (
        [
            (
                header::CACHE_CONTROL,
                "no-store, no-cache, must-revalidate, proxy-revalidate, max-age=0",
            ),
            (header::PRAGMA, "no-cache"),
            (header::EXPIRES, "0"),
        ],
        Json(json!({"object":"list","data":models})),
    )
        .into_response()
}
