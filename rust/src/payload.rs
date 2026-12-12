// The dashboard and proxy consume the same canonical payload rule configuration.
mod validate;
use super::*;
use axum::http::{HeaderMap, Method};
use std::{
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

fn empty() -> Value {
    json!({"default":[],"defaultRaw":[],"override":[],"filter":[]})
}

pub fn file_config() -> Value {
    static CACHE: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(Default::default);
    let mut cached = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((until, config)) = &*cached
        && Instant::now() < *until
    {
        return config.clone();
    }
    let path = ["OMNIROUTE_PAYLOAD_RULES_PATH", "PAYLOAD_RULES_PATH"]
        .into_iter()
        .filter_map(|k| env::var(k).ok())
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "config/payloadRules.json".into());
    let interval = env::var("OMNIROUTE_PAYLOAD_RULES_RELOAD_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n >= 1000)
        .unwrap_or(5000);
    let config = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .and_then(|raw| validate::parse(raw).ok())
        .unwrap_or_else(empty);
    *cached = Some((
        Instant::now() + Duration::from_millis(interval),
        config.clone(),
    ));
    config
}

pub async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    body: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let update = if method == Method::PUT {
        let Ok(raw) = serde_json::from_slice(&body) else {
            return validation::invalid(vec![
                json!({"field":"body","message":"Invalid JSON body"}),
            ]);
        };
        match validate::parse(raw) {
            Ok(config) => Some(config),
            Err(e) => return validation::invalid(e),
        }
    } else {
        None
    };
    app.store
        .run(move |db| {
            let config = if let Some(config) = update {
                native::put(db, "settings", "payloadRules", &config)?;
                config
            } else {
                dashboard::values(db, "settings")?
                    .remove("payloadRules")
                    .and_then(|v| validate::parse(v).ok())
                    .unwrap_or_else(file_config)
            };
            Ok(Json(config).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

fn segments(path: &str) -> impl Iterator<Item = &str> {
    path.split('.').map(str::trim).filter(|s| !s.is_empty())
}
fn safe(path: &str) -> bool {
    !segments(path).any(|s| matches!(s, "__proto__" | "constructor" | "prototype"))
}
fn lookup<'a>(mut root: &'a Value, path: &str) -> Option<&'a Value> {
    if !safe(path) {
        return None;
    }
    for part in segments(path) {
        root = if root.is_array() {
            root.get(part.parse::<usize>().ok()?)?
        } else {
            root.get(part)?
        };
    }
    Some(root)
}
fn matches_when(body: &Value, c: &Value) -> bool {
    let Some(path) = c["path"]
        .as_str()
        .filter(|s| safe(s) && segments(s).next().is_some())
    else {
        return false;
    };
    let actual = lookup(body, path);
    let expected = c.get("value");
    match c["op"].as_str() {
        Some("eq") => expected.is_some() && actual == expected,
        Some("neq") => expected.is_some() && actual != expected,
        Some("exists") => expected.is_none() && actual.is_some(),
        Some("missing") => expected.is_none() && actual.is_none(),
        Some("in") => {
            actual.is_some_and(|v| c["value"].as_array().is_some_and(|list| list.contains(v)))
        }
        _ => false,
    }
}

fn matches_model(spec: &Value, model: &str, protocols: &[&str]) -> bool {
    if let Some(p) = spec["protocol"].as_str()
        && !protocols.iter().any(|s| s.eq_ignore_ascii_case(p.trim()))
    {
        return false;
    }
    let Some(pattern) = spec["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    if pattern == "*" || pattern.eq_ignore_ascii_case(model) {
        return true;
    }
    if !pattern.contains(['*', '?']) {
        return false;
    }
    dashboard::matches(pattern, model)
}

// A sparse array in JavaScript occupies few slots until serialized. In Rust bound
// both nesting and total newly allocated slots per request before touching data.
fn mutate(body: &mut Value, path: &str, value: Option<&Value>, budget: &mut usize) -> Option<()> {
    if !safe(path) {
        return None;
    }
    let parts: Vec<_> = segments(path).take(65).collect();
    if parts.len() > 64 {
        return None;
    }
    let (last, parents) = parts.split_last()?;
    let mut cursor = &mut *body;
    for (i, segment) in parents.iter().enumerate() {
        let index_next = parts[i + 1].bytes().all(|b| b.is_ascii_digit());
        let was_array = cursor.is_array();
        cursor = match cursor {
            Value::Array(list) => {
                let n = segment.parse::<usize>().ok()?;
                if value.is_some() {
                    extend(list, n, budget)?;
                }
                list.get_mut(n)?
            }
            Value::Object(obj) => {
                if value.is_some() {
                    obj.entry(*segment).or_insert(Value::Null)
                } else {
                    obj.get_mut(*segment)?
                }
            }
            _ => return None,
        };
        if value.is_some()
            && ((!cursor.is_array() && !cursor.is_object())
                || (!was_array && index_next != cursor.is_array()))
        {
            *cursor = if index_next { json!([]) } else { json!({}) };
        }
    }
    match cursor {
        Value::Array(list) => {
            let n = last.parse::<usize>().ok()?;
            if let Some(v) = value {
                extend(list, n, budget)?;
                list[n] = v.clone();
            } else if n < list.len() {
                list.remove(n);
            }
        }
        Value::Object(obj) => {
            if let Some(v) = value {
                obj.insert((*last).into(), v.clone());
            } else {
                obj.remove(*last);
            }
        }
        _ => return None,
    }
    if value
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        && parts
            .iter()
            .any(|s| matches!(*s, "thinkingLevel" | "thinking_level"))
    {
        for key in ["generationConfig", "generation_config"] {
            if let Some(gc) = body.get_mut(key) {
                let name = if gc["thinkingConfig"].is_null() {
                    "thinking_config"
                } else {
                    "thinkingConfig"
                };
                if let Some(tc) = gc.get_mut(name).and_then(Value::as_object_mut) {
                    tc.remove("thinkingBudget");
                }
            }
        }
    }
    Some(())
}
fn extend(list: &mut Vec<Value>, n: usize, budget: &mut usize) -> Option<()> {
    if n >= list.len() {
        let size = n.checked_add(1)?;
        *budget = budget.checked_sub(size - list.len())?;
        list.resize(size, Value::Null);
    }
    Some(())
}

pub fn apply(config: &Value, body: &mut Value, model: &str, provider: &str, protocol: &str) {
    let alias = match protocol {
        "openai-responses" | "openai-response" => "openai",
        "antigravity" => "gemini",
        _ => protocol,
    };
    let mut budget = 65536;
    for key in ["default", "defaultRaw", "default-raw", "override", "filter"] {
        let Some(rules) = config[key].as_array() else {
            continue;
        };
        for rule in rules {
            if !rule["models"].as_array().is_some_and(|specs| {
                specs
                    .iter()
                    .any(|s| matches_model(s, model, &[provider, protocol, alias]))
            }) {
                continue;
            }
            if let Some(when) = rule.get("when")
                && !when
                    .as_array()
                    .is_some_and(|cs| cs.iter().all(|c| matches_when(body, c)))
            {
                continue;
            }
            if key == "filter" {
                for path in rule["params"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    mutate(body, path, None, &mut budget);
                }
            } else if let Some(map) = rule["params"].as_object() {
                for (path, value) in map {
                    if key != "override" && lookup(body, path).is_some() {
                        continue;
                    }
                    let parsed = if matches!(key, "defaultRaw" | "default-raw") {
                        value
                            .as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    } else {
                        None
                    };
                    mutate(
                        body,
                        path,
                        Some(parsed.as_ref().unwrap_or(value)),
                        &mut budget,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn responses_inherit_openai_and_conditions_see_prior_writes() {
        let mut body = json!({"x":null,"messages":[{"role":"user"}]});
        let rules = json!({"default":[{"models":[{"name":"*"}],"params":{"x":1,"v":"a"}}],
            "override":[{"models":[{"name":"Test?","protocol":"OpenAI"}],"when":[{"path":"v","op":"eq","value":"a"}],"params":{"messages.0.content":"ok"}}],
            "filter":[{"models":[{"name":"*","protocol":"custom"}],"params":["v"]}]});
        apply(&rules, &mut body, "test1", "custom", "openai-responses");
        assert_eq!(
            body,
            json!({"x":null,"messages":[{"role":"user","content":"ok"}]})
        );
    }
    #[test]
    fn ignores_unbounded_arrays_and_unsafe_keys_in_imported_rules() {
        let mut body = json!({"items":[]});
        let config = json!({"override":[{"models":[{"name":"*"}],"params":{"items.999999999.x":true,"constructor.x":1,"items.0":3}}]});
        apply(&config, &mut body, "m", "custom", "openai");
        assert_eq!(body, json!({"items":[3]}));
    }
}
