use super::*;
use axum::http::Method;
use std::{
    collections::BTreeMap,
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};
static DEFAULTS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("../assets/task-defaults.json")).unwrap());
type Settings = BTreeMap<String, Value>;
#[derive(Default)]
pub struct Stats {
    detected: AtomicU64,
    routed: AtomicU64,
    background: AtomicU64,
}
pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/settings/task-routing",
            get(config).put(config).post(config),
        )
        .route(
            "/api/settings/background-degradation",
            get(config).put(config).post(config),
        )
}
fn read(settings: &Settings, key: &str) -> Value {
    let mut value = DEFAULTS[key].clone();
    let saved = match settings.get(key) {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_default(),
        Some(v) => v.clone(),
        None => return value,
    };
    if let Value::Object(data) = saved {
        value.as_object_mut().unwrap().extend(data);
    }
    value
}
fn contains(s: &str, patterns: &Value) -> bool {
    patterns
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|p| !p.is_empty() && s.contains(&p.to_lowercase()))
}
fn messages(body: &Value) -> &[Value] {
    body["messages"]
        .as_array()
        .or_else(|| body["input"].as_array())
        .map_or(&[], Vec::as_slice)
}
fn text(m: Option<&Value>) -> String {
    match m.map(|m| &m["content"]) {
        Some(Value::String(s)) => s.to_lowercase(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v["text"].as_str())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase(),
        _ => String::new(),
    }
}
fn system(ms: &[Value]) -> String {
    text(
        ms.iter()
            .find(|m| m["role"] == "system" || m["role"] == "developer"),
    )
}
fn detect(body: &Value) -> &'static str {
    let ms = messages(body);
    if ms.iter().any(|m| {
        m["content"].as_array().is_some_and(|arr| {
            arr.iter().any(|v| {
                matches!(
                    v["type"].as_str(),
                    Some("image_url" | "input_image" | "image")
                )
            })
        })
    }) {
        return "vision";
    }
    let sys = system(ms);
    let user = text(ms.iter().rev().find(|m| m["role"] == "user"));
    for name in [
        "background",
        "coding",
        "vision",
        "summarization",
        "analysis",
        "creative",
    ] {
        let def = &DEFAULTS["patterns"][name];
        if contains(&sys, &def["patterns"])
            || contains(&user, &def["patterns"])
            || contains(&user, &def["userPatterns"])
        {
            return name;
        }
    }
    "chat"
}
pub fn choose(
    settings: &Settings,
    stats: &Stats,
    body: &Value,
    model: &str,
    background: bool,
) -> Option<String> {
    if settings.contains_key("backgroundDegradation") {
        let cfg = read(settings, "backgroundDegradation");
        if cfg["enabled"] == true
            && let Some(target) = cfg["degradationMap"][model]
                .as_str()
                .filter(|s| !s.is_empty())
        {
            let small = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
                .iter()
                .find_map(|k| body[k].as_u64())
                .is_some_and(|n| (1..50).contains(&n));
            let ms = messages(body);
            if background
                || small
                || (ms.iter().filter(|m| m["role"] == "user").count() <= 3
                    && contains(&system(ms), &cfg["detectionPatterns"]))
            {
                stats.background.fetch_add(1, Relaxed);
                return Some(target.into());
            }
        }
    }
    if settings.contains_key("taskRouting") {
        let cfg = read(settings, "taskRouting");
        if cfg["enabled"] == true && cfg["detectionEnabled"] == true {
            stats.detected.fetch_add(1, Relaxed);
            if let Some(target) = cfg["taskModelMap"][detect(body)]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                stats.routed.fetch_add(1, Relaxed);
                return Some(target.into());
            }
        }
    }
    None
}
async fn config(
    State(app): State<App>,
    uri: axum::http::Uri,
    method: Method,
    bytes: axum::body::Bytes,
) -> Response {
    let task = uri.path().ends_with("task-routing");
    let key = if task {
        "taskRouting"
    } else {
        "backgroundDegradation"
    };
    let data: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    if method != Method::GET && !data.is_object() {
        return bad("Expected JSON object");
    }
    let stats = &app.server.as_ref().unwrap().task_stats;
    let update = method == Method::PUT;
    let fields = if task && update {
        match validation::normalize("task-routing", data.clone()) {
            Ok(v) => v,
            Err(e) => return bad(e),
        }
    } else {
        data.clone()
    };
    let mut value = match app
        .store
        .run(move |db| {
            let mut value = read(&dashboard::values(db, "settings")?, key);
            if update {
                for (k, v) in fields.as_object().unwrap() {
                    if k == "stats" {
                        continue;
                    }
                    let valid = match &DEFAULTS[key][k] {
                        Value::Bool(_) => v.is_boolean(),
                        Value::Array(_) => {
                            v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
                        }
                        Value::Object(_) => v
                            .as_object()
                            .is_some_and(|m| m.values().all(Value::is_string)),
                        _ => false,
                    };
                    if !valid {
                        return Ok(None);
                    }
                    value[k] = v.clone();
                }
                value.as_object_mut().unwrap().remove("stats");
                native::put(db, "settings", key, &json!(value.to_string()))?;
            }
            Ok(Some(value))
        })
        .await
    {
        Ok(Some(v)) => v,
        Ok(None) => return bad("Invalid task settings"),
        Err(e) => return internal(e),
    };
    if method == Method::POST {
        match data["action"].as_str() {
            Some("detect") if task => {
                let name = detect(&data["body"]);
                let preferred = value["taskModelMap"][name]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("(no override)");
                return Json(json!({"taskType":name,"preferredModel":preferred})).into_response();
            }
            Some("reset-stats") => {
                if task {
                    stats.detected.store(0, Relaxed);
                    stats.routed.store(0, Relaxed);
                } else {
                    stats.background.store(0, Relaxed);
                }
                value = json!({});
            }
            _ => return bad("Unknown action"),
        }
    }
    if method != Method::GET {
        value["success"] = true.into()
    } else if task {
        value["defaultTaskModelMap"] = DEFAULTS[key]["taskModelMap"].clone();
        value["defaultTaskPatterns"] = DEFAULTS["patterns"].clone();
    }
    value["stats"] = if task {
        json!({"detected":stats.detected.load(Relaxed),"routed":stats.routed.load(Relaxed)})
    } else {
        json!({"detected":stats.background.load(Relaxed),"tokensSaved":0})
    };
    Json(value).into_response()
}
