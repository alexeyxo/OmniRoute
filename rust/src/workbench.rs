use super::*;
use crate::config::Format;
use axum::{body::Body, extract::Query, http::Method};
use std::collections::BTreeMap;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/translator/load", get(files))
        .route("/api/translator/save", post(files))
        .route("/api/translator/history", get(events))
        .route("/api/translator/detect", post(process))
        .route("/api/translator/translate", post(process))
        .route("/api/translator/send", post(process))
}
async fn files(
    State(app): State<App>,
    method: Method,
    Query(q): Query<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    let data: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let data = if method == Method::POST {
        match validation::normalize("translatorSave", data) {
            Ok(v) => v,
            Err(e) => return bad(e),
        }
    } else {
        data
    };
    let Some(file) = q
        .get("file")
        .map(String::as_str)
        .or_else(|| data["file"].as_str())
        .filter(|s| {
            matches!(
                *s,
                "1_req_client.json"
                    | "3_req_openai.json"
                    | "4_req_target.json"
                    | "5_res_provider.txt"
            )
        })
        .map(String::from)
    else {
        return bad("Invalid translator file");
    };
    app.store
        .run(move |db| {
            if method == Method::POST {
                if !data["content"].is_string() {
                    return Ok(bad("Expected text content"));
                }
                native::put(db, "translator", &file, &data["content"])?;
                return Ok(Json(json!({"success":true})).into_response());
            }
            match dashboard::values(db, "translator")?.remove(&file) {
                Some(content) => {
                    Ok(Json(json!({"success":true,"content":content})).into_response())
                }
                None => Ok(admin::missing()),
            }
        })
        .await
        .unwrap_or_else(internal)
}
async fn events(State(app): State<App>, Query(q): Query<BTreeMap<String, String>>) -> Response {
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let rows = native::rows(
            db,
            "SELECT id,timestamp,model,provider,path endpoint,source_format,target_format,duration latency,status status_code,CASE WHEN status<400 THEN 'success' ELSE 'error' END status FROM call_logs WHERE source_format IS NOT NULL ORDER BY timestamp DESC LIMIT ?",
            [limit],
        )?;
        let n: i64 = db.query_row(
            "SELECT count(*) FROM call_logs WHERE source_format IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(Json(json!({"success":true,"events":rows,"total":n})).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}
fn detect(body: &Value) -> &'static str {
    if body.get("conversationState").is_some() {
        "kiro"
    } else if body.get("contents").is_some() {
        "gemini"
    } else if body.get("input").is_some() {
        "openai-responses"
    } else if body.get("anthropic_version").is_some()
        || body.get("system").is_some()
        || body["tools"][0].get("input_schema").is_some()
        || body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|msg| msg["content"].as_array())
            .flatten()
            .any(|v| {
                matches!(
                    v["type"].as_str(),
                    Some("tool_use" | "tool_result" | "image")
                )
            })
    {
        "claude"
    } else {
        "openai"
    }
}
async fn process(
    State(app): State<App>,
    uri: axum::http::Uri,
    Json(data): Json<Value>,
) -> Response {
    let wrapper = &data["body"];
    let input = wrapper.get("body").unwrap_or(wrapper);
    if !input.is_object() {
        if uri.path().ends_with("/send") {
            let mut details = validation::string_issues(&data, &["provider"]);
            details.push(json!({"field":"body","message":"Invalid input: expected object"}));
            return (StatusCode::BAD_REQUEST,Json(json!({"success":false,"error":{"message":"Invalid request","details":details}}))).into_response();
        }
        return bad("Missing request body");
    }
    let source = data["sourceFormat"]
        .as_str()
        .unwrap_or_else(|| detect(input));
    if uri.path().ends_with("/detect") {
        return Json(json!({"success":true,"format":source})).into_response();
    }
    let step = &data["step"];
    let snapshot = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let id = data["provider"].as_str().unwrap_or_default();
    let provider = snapshot
        .routes
        .providers
        .iter()
        .find(|p| p.id == id || p.alias == id);
    if uri.path().ends_with("/send") {
        let Some(p) = provider else {
            return bad("No active provider connection");
        };
        let endpoint = if source == "claude" {
            "messages"
        } else {
            "chat/completions"
        };
        let req = Request::post(format!("/v1/providers/{}/{endpoint}", p.id))
            .extension(proxy::TranslatorPreview)
            .header("content-type", "application/json")
            .body(Body::from(input.to_string()))
            .unwrap();
        return proxy::forward(State(app), req).await;
    }
    let target = if step == 2 {
        "openai"
    } else {
        data["targetFormat"].as_str().unwrap_or_else(|| {
            if provider.is_some_and(|p| p.kiro_profile.is_some()) || matches!(id, "kiro" | "kr") {
                "kiro"
            } else if provider.is_some_and(|p| p.format == Format::Anthropic)
                || matches!(id, "claude" | "anthropic")
            {
                "claude"
            } else {
                "openai"
            }
        })
    };
    let now = chrono::Utc::now();
    let result = if step == 1 {
        json!({"timestamp":now,"endpoint":wrapper.get("endpoint").cloned().unwrap_or(json!("/v1/messages")),"headers":wrapper.get("headers").cloned().unwrap_or(json!({})),"body":input,"_detectedFormat":source})
    } else if step == 4 {
        let Some(p) = provider else {
            return bad("No active provider connection");
        };
        let endpoint = if p.kiro_profile.is_some() {
            "generateAssistantResponse"
        } else if p.format == Format::Anthropic {
            "messages"
        } else {
            "chat/completions"
        };
        json!({"timestamp":now,"url":format!("{}/{endpoint}",p.base),"headers":{"Content-Type":"application/json"},"body":input})
    } else if step == "direct" || step == 2 || step == 3 {
        let translated = match (source, target) {
            ("gemini", "openai") => {
                match compat::gemini(
                    input,
                    input["model"].as_str().unwrap_or_default(),
                    input["stream"] == true,
                ) {
                    Ok(v) => v,
                    Err(e) => return bad(e),
                }
            }
            ("ollama", "openai") => match compat::ollama(input) {
                Ok(v) => v,
                Err(e) => return bad(e),
            },
            ("openai" | "claude" | "anthropic", "kiro") => {
                let Some(model) = input["model"]
                    .as_str()
                    .map(|m| {
                        m.strip_prefix("kr/")
                            .or_else(|| m.strip_prefix("kiro/"))
                            .unwrap_or(m)
                    })
                    .filter(|m| !m.trim().is_empty())
                else {
                    return bad("Missing model for Kiro");
                };
                match kiro::request(input, model, "") {
                    Ok(v) => v,
                    Err(e) => return bad(e),
                }
            }
            _ => {
                let format = match (source, target) {
                    (a, b) if a == b => None,
                    ("openai", "claude" | "anthropic") => Some(Format::Anthropic),
                    ("claude" | "anthropic", "openai") => Some(Format::Openai),
                    _ => return bad("Unsupported translation"),
                };
                match format {
                    None => input.clone(),
                    Some(f) => match translate::request(input, f) {
                        Ok(mut v) => {
                            v["model"] = input["model"].clone();
                            if f == Format::Anthropic && step == "direct" {
                                v["stream"] = json!(input["stream"] != false);
                                for msg in v["messages"].as_array_mut().into_iter().flatten() {
                                    if let Some(text) = msg["content"].as_str() {
                                        msg["content"] = json!([{"type":"text","text":text}]);
                                    }
                                }
                            }
                            v
                        }
                        Err(e) => return bad(e),
                    },
                }
            }
        };
        if step == "direct" {
            translated
        } else {
            json!({"timestamp":now,"headers":{},"body":translated})
        }
    } else {
        return bad("Unknown translation step");
    };
    Json(json!({"success":true,"sourceFormat":source,"targetFormat":target,"result":result}))
        .into_response()
}
