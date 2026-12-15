use super::*;
use crate::provider_http;
use menu::Menu;
use rusqlite::OptionalExtension;
use serde::{Serialize, Serializer, ser::SerializeMap};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

static COOLDOWN: LazyLock<Mutex<BTreeMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));
const TYPESAFE: &str = "https://api.typesafe.ai";
const MAX_BYTES: usize = 64 * 1024;

fn failed(reason: &str) -> Value {
    json!({"status":"failed","reason":reason})
}

// Preserve menu order on the wire as well as in the dashboard.
struct Options<'a>(&'a Menu, &'a Value);
impl Serialize for Options<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.ids.len()))?;
        for id in &self.0.ids {
            map.serialize_entry(id, self.0.description(id, self.1))?;
        }
        map.end()
    }
}
#[derive(Serialize)]
struct Question<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    instructions: &'a str,
    criteria: Options<'a>,
}
#[derive(Serialize)]
struct Questions<'a> {
    route: Question<'a>,
}
#[derive(Serialize)]
struct RequestBody<'a> {
    model: &'a str,
    state: &'a str,
    questions: Questions<'a>,
}

fn body(
    model: &str,
    prompt: &str,
    menu: &Menu,
    config: &Value,
    chat: bool,
    typesafe: bool,
) -> String {
    let instructions = if typesafe {
        "Which of these configured models is the most appropriate for this request?"
    } else {
        SPEC["decision"]["instructions"].as_str().unwrap()
    };
    let questions = Questions {
        route: Question {
            kind: "choice",
            instructions,
            criteria: Options(menu, &config["descriptions"]),
        },
    };
    if !chat {
        return serde_json::to_string(&RequestBody {
            model,
            state: prompt,
            questions,
        })
        .unwrap();
    }
    let question = serde_json::to_string_pretty(&questions).unwrap();
    json!({"model":model,"stream":false,"temperature":0,"max_tokens":256,"messages":[
        {"role":"system","content":SPEC["decision"]["system"]},
        {"role":"user","content":format!("STATE:\n{prompt}\n\nQUESTIONS:\n{question}")}
    ]})
    .to_string()
}

fn endpoint(base: &str, chat: bool) -> Option<Url> {
    let mut url = base_url(base)?;
    let path = url.path().trim_end_matches('/');
    let suffix = if !chat {
        "/v1/systemone"
    } else if path.ends_with("/chat/completions") {
        ""
    } else if path.ends_with("/v1") {
        "/chat/completions"
    } else {
        "/v1/chat/completions"
    };
    url.set_path(&format!("{path}{suffix}"));
    Some(url)
}

async fn credential(app: &App, url: &Url, id: Option<&str>, typesafe: bool) -> Option<String> {
    if id.is_none() && !typesafe {
        return None;
    }
    let secrets = app.shared.clone()?;
    let id = id.map(str::to_owned);
    let origin = url.origin();
    app.store
        .run(move |db| {
            let selected = db
                .query_row(
                    "SELECT c.api_key,coalesce(CASE WHEN json_valid(c.provider_specific_data)
               THEN json_extract(c.provider_specific_data,'$.baseUrl') END,n.base_url),c.provider
             FROM provider_connections c LEFT JOIN provider_nodes n ON n.id=c.provider
             WHERE c.is_active=1 AND (?1 IS NULL OR c.id=?1) AND (?2=0 OR c.provider='typesafe')
               AND length(trim(c.api_key))>0 ORDER BY c.priority,c.id LIMIT 1",
                    params![id, typesafe],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((key, base, provider)) = selected else {
                return Ok(None);
            };
            // An unsaved endpoint may not receive an unrelated connection's key.
            if !typesafe
                && !base
                    .as_deref()
                    .or((provider == "typesafe").then_some(TYPESAFE))
                    .and_then(base_url)
                    .is_some_and(|u| u.origin() == origin)
            {
                return Ok(None);
            }
            Ok(secrets
                .decode(key)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()))
        })
        .await
        .ok()
        .flatten()
}

async fn post(url: &Url, body: String, key: Option<String>) -> Result<Value, Value> {
    let network = || failed("network_error");
    let url = provider_http::endpoint(url.as_str()).ok_or_else(network)?;
    let client = provider_http::client(&url).await.map_err(|_| network())?;
    let mut request = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-omniroute-decision-model", "1")
        .body(body);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let mut response = request.send().await.map_err(|_| network())?;
    let status = response.status();
    if status.is_redirection() && response.headers().contains_key("location") {
        return Err(
            json!({"status":"failed","reason":"network_error","httpStatus":status.as_u16()}),
        );
    }
    if !status.is_success() {
        return Err(json!({"status":"failed","reason":"http_error","httpStatus":status.as_u16()}));
    }
    let mut buffer = Vec::new();
    let invalid = || failed("invalid_response");
    while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
        if buffer.len() + chunk.len() > MAX_BYTES {
            return Err(invalid());
        }
        buffer.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buffer).map_err(|_| invalid())
}

fn chat_answer(data: &Value) -> Option<Value> {
    let choices = data["choices"].as_array()?;
    let mut text = String::new();
    for (i, c) in choices.iter().enumerate() {
        if !c.is_object() || c.get("message").is_some_and(|v| !v.is_object()) {
            return None;
        }
        let content = &c["message"]["content"];
        let value = match content {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            Value::Array(a) => a
                .iter()
                .map(|p| p.as_str().or_else(|| p["text"].as_str()))
                .collect::<Option<Vec<_>>>()?
                .join("\n"),
            _ => return None,
        };
        if i == 0 {
            text = value;
        }
    }
    let raw = text
        .split_once("```")
        .and_then(|(_, s)| s.split_once("```"))
        .map(|(s, _)| s)
        .unwrap_or(&text);
    let s = raw.strip_prefix("json").unwrap_or(raw).trim();
    let value: Value = serde_json::from_str(s)
        .ok()
        .or_else(|| serde_json::from_str(s.get(s.find('{')?..=s.rfind('}')?)?).ok())?;
    Some(value["answers"]["route"].clone())
}
fn finite(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
}
fn answer(data: &Value, menu: &Menu, chat: bool, typesafe: bool, elapsed: u128) -> Value {
    let invalid = || failed("invalid_response");
    let parsed = if chat {
        chat_answer(data)
    } else {
        Some(data["answers"]["route"].clone())
    };
    let Some(route) = parsed else {
        return invalid();
    };
    if !typesafe && route["type"] == "refusal" {
        return failed("refused");
    }
    if (typesafe || route.get("type").is_some()) && route["type"] != "choice" {
        return invalid();
    }
    let Some(choice) = route["choice"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return invalid();
    };
    if !typesafe && !menu.ids.iter().any(|s| s == choice) {
        return failed("out_of_menu");
    }
    let confidence = if typesafe {
        let Some(n) = finite(&route["confidence"]).filter(|n| (0.0..=1.0).contains(n)) else {
            return invalid();
        };
        n
    } else {
        route["confidence"]
            .as_f64()
            .unwrap_or_default()
            .clamp(0., 1.)
    };
    let raw = &route["probabilities"];
    let probabilities = if typesafe {
        let Some(map) = raw.as_object() else {
            return invalid();
        };
        let mut out = json!({});
        for (k, v) in map {
            let Some(n) = finite(v).filter(|n| *n >= 0.) else {
                return invalid();
            };
            out[k] = json!(n);
        }
        out
    } else if raw
        .as_object()
        .is_some_and(|m| m.values().all(Value::is_number))
    {
        raw.clone()
    } else {
        json!({})
    };
    let mut test = json!({"status":"selected","choice":choice,"confidence":confidence,"probabilities":probabilities,"latencyMs":elapsed});
    if let Some(name) = data["model"].as_str().map(str::trim)
        && name.len() <= 100
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:/@+-".contains(&b))
    {
        test["backendModel"] = json!(name);
    }
    test
}

pub(super) async fn decide(app: &App, config: &Value, menu: &Menu, prompt: &str) -> Value {
    let typesafe = config["decider"] == "systemone";
    let chat = !typesafe && config["wire"] == "openai-chat";
    let model = config["model"]
        .as_str()
        .unwrap_or(if typesafe { "jev-latest" } else { "" });
    let base = if typesafe {
        TYPESAFE
    } else {
        config["baseUrl"].as_str().unwrap_or_default()
    };
    let Some(url) = endpoint(base, chat).filter(|_| !model.is_empty()) else {
        return failed("not_configured");
    };
    if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        && (url.port_or_known_default() == app.server.as_ref().map(|s| s.port)
            || url.port_or_known_default()
                == Some(
                    std::env::var("PORT")
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(20128),
                ))
    {
        return failed("recursion");
    }
    if !typesafe {
        let mut entries = COOLDOWN.lock().unwrap();
        entries.retain(|_, end| *end > Instant::now());
        if entries.contains_key(url.as_str()) {
            return failed("cooldown");
        }
    }
    let id = config["connectionId"].as_str();
    let mut key = credential(app, &url, id, typesafe).await;
    if key.is_none() && id.is_none() && typesafe {
        key = std::env::var("OMNIROUTE_DECISION_API_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }
    if key.is_none() && (typesafe || id.is_some()) {
        return failed("missing_credential");
    }
    let timeout = Duration::from_millis(config["timeoutMs"].as_u64().unwrap_or(2000));
    // The upstream preview takes a JavaScript string slice after validation.
    let mut units = 0;
    let end = prompt
        .char_indices()
        .find_map(|(i, c)| {
            units += c.len_utf16();
            (units > 8000).then_some(i)
        })
        .unwrap_or(prompt.len());
    let body = body(model, &prompt[..end], menu, config, chat, typesafe);
    let start = Instant::now();
    match tokio::time::timeout(timeout, post(&url, body, key))
        .await
        .unwrap_or_else(|_| Err(failed("timeout")))
    {
        Ok(data) => answer(&data, menu, chat, typesafe, start.elapsed().as_millis()),
        Err(error) => {
            if !typesafe
                && matches!(
                    error["reason"].as_str(),
                    Some("network_error" | "http_error" | "timeout")
                )
            {
                COOLDOWN
                    .lock()
                    .unwrap()
                    .insert(url.to_string(), Instant::now() + Duration::from_secs(30));
            }
            error
        }
    }
}
