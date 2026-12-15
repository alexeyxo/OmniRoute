mod cache_config;
mod embedding;
mod embedding_options;
pub(crate) mod purge;
use super::*;
use axum::{extract::Query, http::Method};
use std::collections::BTreeMap;
type Settings = BTreeMap<String, Value>;
pub fn routes() -> Router<App> {
    let mut r = Router::new()
        .route(
            "/api/settings/cache-config",
            get(cache_config::handle).put(cache_config::handle),
        )
        .route(
            "/api/settings/cache-config/test-embedding",
            post(embedding::probe),
        )
        .route(
            "/api/settings/cache-config/embedding-options",
            get(embedding_options::handle),
        )
        .route(
            "/api/settings/payload-rules",
            get(payload::handle).put(payload::handle),
        )
        .route(
            "/api/settings/purge-usage-history",
            post(purge::reset::handle),
        )
        .route("/api/settings/purge-logs", post(purge::handle))
        .route("/api/settings/purge-call-logs", post(purge::handle))
        .route("/api/settings/purge-request-history", post(purge::handle))
        .route("/api/settings/purge-detailed-logs", post(purge::handle))
        .route("/api/settings/purge-quota-snapshots", post(purge::handle))
        .route(
            "/api/settings/combo-defaults",
            get(preferences).patch(preferences),
        )
        .route(
            "/api/settings/model-aliases",
            get(preferences)
                .put(preferences)
                .post(preferences)
                .delete(preferences),
        )
        .route(
            "/api/settings/proxy",
            get(preferences).put(preferences).delete(preferences),
        );
    for path in [
        "/api/settings/memory",
        "/api/settings/auto-disable-accounts",
        "/api/settings/system-prompt",
        "/api/settings/thinking-budget",
        "/api/settings/codex-service-tier",
    ] {
        r = r.route(path, get(preferences).put(preferences))
    }
    r
}
fn storage_key<'a>(group: &str, field: &'a str) -> &'a str {
    match (group, field) {
        ("memory", "embeddingSource") => "memoryEmbeddingSource",
        ("memory", "embeddingProviderModel") => "memoryEmbeddingProviderModel",
        ("memory", "customBaseUrl") => "memoryEmbeddingCustomBaseUrl",
        ("memory", "customModelId") => "memoryEmbeddingCustomModelId",
        ("memory", "transformersEnabled") => "memoryTransformersEnabled",
        ("memory", "staticEnabled") => "memoryStaticEnabled",
        ("memory", "rerankEnabled") => "memoryRerankEnabled",
        ("memory", "rerankProviderModel") => "memoryRerankProviderModel",
        ("memory", "vectorStore") => "memoryVectorStore",
        ("memory", "primaryBackend") => "memoryPrimaryBackend",
        ("memory", "fallbackBackends") => "memoryFallbackBackends",
        ("memory", "backendConfigs") => "memoryBackendConfigs",
        ("memory", "enabled") => "memoryEnabled",
        ("memory", "maxTokens") => "memoryMaxTokens",
        ("memory", "retentionDays") => "memoryRetentionDays",
        ("memory", "strategy") => "memoryStrategy",
        ("auto-disable-accounts", "enabled") => "autoDisableBannedAccounts",
        ("auto-disable-accounts", "scope") => "autoDisableBannedScope",
        ("auto-disable-accounts", "threshold") => "autoDisableBannedThreshold",
        _ => field,
    }
}
fn defaults(group: &str) -> (&'static str, Value) {
    match group {
        "system-prompt" => (
            "systemPrompt",
            json!({"enabled":false,"prefixPrompt":"","suffixPrompt":""}),
        ),
        "thinking-budget" => (
            "thinkingBudget",
            json!({"mode":"passthrough","customBudget":10240,"effortLevel":"medium"}),
        ),
        "codex-service-tier" => ("codexServiceTier", json!({"enabled":false})),
        "memory" => (
            "",
            json!({"enabled":false,"maxTokens":2000,"retentionDays":30,"strategy":"hybrid","skillsEnabled":true,"embeddingSource":"auto","embeddingProviderModel":null,"customBaseUrl":null,"customModelId":null,"transformersEnabled":false,"staticEnabled":false,"rerankEnabled":false,"rerankProviderModel":null,"vectorStore":"auto","primaryBackend":"sqlite","fallbackBackends":[],"backendConfigs":{}}),
        ),
        "combo-defaults" => (
            "",
            json!({"comboDefaults":{"strategy":"priority","maxRetries":1,"retryDelayMs":2000,"fallbackDelayMs":0,"reasoningTokenBufferEnabled":true,"zeroLatencyOptimizationsEnabled":false,"handoffThreshold":0.85,"handoffModel":"","maxMessagesForSummary":30,"maxComboDepth":3,"trackMetrics":true},"providerOverrides":{}}),
        ),
        "auto-disable-accounts" => ("", json!({"enabled":false,"threshold":3,"scope":"all"})),
        "proxy" => (
            "",
            json!({"global":null,"providers":{},"combos":{},"keys":{}}),
        ),
        _ => unreachable!(),
    }
}
fn decoded(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_default(),
        Some(v) => v.clone(),
        None => Value::Null,
    }
}
async fn preferences(
    State(app): State<App>,
    method: Method,
    uri: axum::http::Uri,
    Query(q): Query<BTreeMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    let group = uri.path().rsplit('/').next().unwrap();
    let data = if method == Method::GET {
        Settings::new()
    } else {
        let raw: Value = if body.is_empty() && group == "proxy" {
            json!({})
        } else {
            match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => return bad("Expected settings object"),
            }
        };
        let input = if group == "memory" {
            let issues = validation::memory_issues(&raw);
            if !issues.is_empty() {
                return validation::invalid(issues);
            }
            raw
        } else if group == "proxy" {
            raw
        } else {
            let schema = if group == "model-aliases" {
                format!("{group}:{method}")
            } else {
                group.to_string()
            };
            match validation::normalize(&schema, raw) {
                Ok(v) => v,
                Err(e) => return bad(e),
            }
        };
        match serde_json::from_value(input) {
            Ok(v) => v,
            Err(_) => return bad("Expected settings object"),
        }
    };
    let secrets = app.shared.clone().unwrap();
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let group = uri.path().rsplit('/').next().unwrap();
            let ns = if group == "proxy" {
                "proxyConfig"
            } else {
                "settings"
            };
            let old = dashboard::values(&tx, ns)?;
            if group == "model-aliases" {
                let mut custom = decoded(old.get("modelAliases"));
                if !custom.is_object() {
                    custom = json!({})
                }
                if method != Method::GET {
                    if method == Method::PUT {
                        custom = data.get("aliases").cloned().unwrap_or_default()
                    } else {
                        let Some(from) = data
                            .get("from")
                            .and_then(Value::as_str)
                            .or_else(|| q.get("from").map(String::as_str))
                        else {
                            return Ok(bad("Missing alias"));
                        };
                        if method == Method::DELETE {
                            custom.as_object_mut().unwrap().remove(from);
                        } else {
                            custom[from] = data.get("to").cloned().unwrap_or_default()
                        }
                    }
                    if !custom
                        .as_object()
                        .is_some_and(|m| m.values().all(Value::is_string))
                    {
                        return Ok(bad("Invalid aliases"));
                    }
                    native::put(&tx, ns, "modelAliases", &json!(custom.to_string()))?;
                }
                tx.commit()?;
                if method == Method::GET {
                    let built_in = &*dashboard::DEPRECATIONS;
                    let mut all = json!(built_in);
                    all.as_object_mut()
                        .unwrap()
                        .extend(custom.as_object().unwrap().clone());
                    return Ok(
                        Json(json!({"builtIn":built_in,"custom":custom,"all":all})).into_response()
                    );
                }
                return Ok(Json(json!({"success":true,"custom":custom})).into_response());
            }
            let (key, mut view) = defaults(group);
            if key.is_empty() {
                for (field, v) in view.as_object_mut().unwrap() {
                    if let Some(existing) = old.get(storage_key(group, field)) {
                        *v = existing.clone();
                    }
                }
            } else if !(group == "thinking-budget" && method == Method::PUT)
                && let Value::Object(fields) = decoded(old.get(key))
            {
                view.as_object_mut().unwrap().extend(fields);
            }
            if group == "system-prompt" {
                let legacy = view.as_object_mut().unwrap().remove("prompt");
                if view["suffixPrompt"] == ""
                    && let Some(text) = legacy.filter(Value::is_string)
                {
                    view["suffixPrompt"] = text;
                }
            }
            if group == "proxy" && method != Method::GET {
                if let Err(e) = egress::update_legacy(&mut view, &secrets, method, &q, data) {
                    return Ok(bad(e));
                }
                for (k, v) in view.as_object().unwrap() {
                    native::put(&tx, ns, k, v)?;
                }
            } else if method != Method::GET {
                let mut data = data;
                if group == "system-prompt"
                    && let Some(legacy) = data.remove("prompt")
                    && view["suffixPrompt"] == ""
                {
                    data.entry("suffixPrompt".to_owned()).or_insert(legacy);
                }
                for (field, mut v) in data {
                    if group == "memory"
                        && matches!(field.as_str(), "customBaseUrl" | "customModelId")
                        && let Some(s) = v.as_str()
                    {
                        let trimmed = s.trim();
                        v = if trimmed.is_empty() {
                            Value::Null
                        } else if field == "customBaseUrl" {
                            json!(trimmed.trim_end_matches('/'))
                        } else {
                            json!(trimmed)
                        };
                    }
                    if let Some(d) = view.get(&field) {
                        if group != "memory"
                            && std::mem::discriminant(&v) != std::mem::discriminant(d)
                        {
                            return Ok(bad(format!("Invalid {field}")));
                        }
                    } else if key.is_empty() {
                        return Ok(bad("Unknown preference"));
                    }
                    if key.is_empty() {
                        native::put(&tx, ns, storage_key(group, &field), &v)?
                    }
                    view[field] = v;
                }
                if !key.is_empty() {
                    native::put(&tx, ns, key, &view)?;
                }
            }
            if group == "proxy" {
                egress::redact_legacy(&mut view)
            }
            tx.commit()?;
            Ok(Json(view).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
pub fn apply(settings: &Settings, body: &mut Value, endpoint: &str) {
    if !matches!(endpoint, "chat/completions" | "messages" | "responses") {
        return;
    }
    if let Some(prompt) = settings.get("systemPrompt")
        && prompt["enabled"] == true
    {
        let prefix = prompt["prefixPrompt"].as_str().unwrap_or_default();
        let suffix = prompt["suffixPrompt"]
            .as_str()
            .or_else(|| prompt["prompt"].as_str())
            .unwrap_or_default();
        let wrap = |content: &mut Value| {
            if let Some(parts) = content.as_array_mut() {
                if !prefix.is_empty() {
                    parts.insert(0, json!({"type":"text","text":prefix}));
                }
                if !suffix.is_empty() {
                    parts.push(json!({"type":"text","text":suffix}));
                }
            } else {
                *content = json!(
                    [prefix, content.as_str().unwrap_or_default(), suffix]
                        .into_iter()
                        .filter(|v| !v.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n")
                );
            }
        };
        if !prefix.is_empty() || !suffix.is_empty() {
            if endpoint == "chat/completions" {
                if let Some(messages) = body["messages"].as_array_mut() {
                    if let Some(msg) = messages
                        .iter_mut()
                        .find(|m| m["role"] == "system" || m["role"] == "developer")
                    {
                        wrap(&mut msg["content"]);
                    } else {
                        let mut content = Value::Null;
                        wrap(&mut content);
                        messages.insert(0, json!({"role":"system","content":content}));
                    }
                }
            } else {
                let key = if endpoint == "messages" {
                    "system"
                } else {
                    "instructions"
                };
                wrap(&mut body[key]);
            }
        }
    }
    if let Some(config) = settings.get("thinkingBudget") {
        match config["mode"].as_str() {
            Some("auto") => {
                for key in ["thinking", "reasoning_effort", "thinking_budget"] {
                    body.as_object_mut().unwrap().remove(key);
                }
            }
            Some("custom") if endpoint == "messages" => {
                if let Some(n) = config["customBudget"].as_u64() {
                    body["thinking"] = json!({"type":"enabled","budget_tokens":n})
                }
            }
            Some("custom") if endpoint == "chat/completions" => {
                body["reasoning_effort"] = config["effortLevel"].clone()
            }
            _ => {}
        }
    }
}
