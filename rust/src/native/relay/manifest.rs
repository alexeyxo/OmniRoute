//! Serve byte-stable registry data and merge live service models on each request.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

const CATALOG: &str = include_str!("../../../schema/relay-manifest.json");
const SERVICES: [(&str, &str); 2] = [("9router", "9router"), ("cliproxyapi", "cliproxy")];

#[derive(Default)]
struct Index {
    provider: HashMap<String, bool>,
    model: HashMap<String, bool>,
}
static INDEX: LazyLock<Index> = LazyLock::new(|| {
    let registry: Value = serde_json::from_str(CATALOG).expect("generated provider registry");
    let mut index = Index::default();
    for row in registry["providers"].as_array().unwrap() {
        let id = row["id"].as_str().unwrap();
        if SERVICES.iter().any(|(plugin, _)| *plugin == id) {
            continue;
        }
        let eligible = row["sidecar"]["eligible"] == true;
        index.provider.insert(id.to_owned(), eligible);
        if let Some(alias) = row["alias"].as_str() {
            index.provider.entry(alias.to_owned()).or_insert(eligible);
        }
        for model in row["models"].as_array().unwrap() {
            if let Some(name) = model["id"].as_str() {
                index.model.entry(name.to_owned()).or_insert(eligible);
            }
        }
    }
    index
});
pub(super) fn eligibility(model: &str) -> Option<bool> {
    model
        .split_once('/')
        .and_then(|(name, _)| INDEX.provider.get(name))
        .or_else(|| INDEX.model.get(model))
        .copied()
}

// The ETag hashes the exact response bytes, including JSON field order.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Model<'a> {
    id: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_length: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<&'a Value>,
    supports_reasoning: bool,
    supports_vision: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    unsupported_params: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_format: Option<&'a str>,
}
fn models(db: &Connection, plugin: &str, tool: &str) -> Result<Vec<String>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT value FROM key_value WHERE namespace='serviceModels' AND key=?1
         AND coalesce((SELECT provider_expose FROM version_manager WHERE tool=?2),1)=1",
            [plugin, tool],
            |row| row.get(0),
        )
        .optional()?;
    let mut seen = HashSet::new();
    let mut output = Vec::new();
    let rows: Vec<Value> = raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    for row in rows {
        let Some(raw) = row["id"].as_str().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let id = if raw.contains('/') {
            raw.to_owned()
        } else {
            format!("{plugin}/{raw}")
        };
        if row["available"] == false || !seen.insert(id.clone()) {
            continue;
        }
        let number = |k: &str| row.get(k).filter(|v| v.is_number());
        output.push(serde_json::to_string(&Model {
            id: &id,
            name: row["name"].as_str().unwrap_or(&id),
            context_length: number("contextLength"),
            max_output_tokens: number("maxOutputTokens"),
            supports_reasoning: row["supportsReasoning"] == true,
            supports_vision: row["supportsVision"] == true,
            unsupported_params: row
                .get("unsupportedParams")
                .filter(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            target_format: row["targetFormat"].as_str(),
        })?);
    }
    Ok(output)
}
pub(super) async fn get(State(app): State<App>, headers: HeaderMap) -> Response {
    let additions = app
        .store
        .run(|db| Ok(SERVICES.map(|(plugin, tool)| models(db, plugin, tool).unwrap_or_default())))
        .await;
    let Ok(additions) = additions else {
        return fault(503, "Service temporarily unavailable");
    };
    let mut body = CATALOG.trim_end().to_owned();
    // Insert from the end so offsets in the immutable template remain valid.
    for ((plugin, _), items) in SERVICES.into_iter().zip(additions).rev() {
        if items.is_empty() {
            continue;
        }
        let marker = format!(r#"{{"id":"{plugin}","format":"#);
        let start = CATALOG.rfind(&marker).expect("service template");
        let prefix = r#""models":["#;
        let offset = CATALOG[start..].find(prefix).expect("service model list");
        body.insert_str(start + offset + prefix.len(), &items.join(","));
    }
    let etag = format!(
        r#""{}""#,
        URL_SAFE_NO_PAD.encode(Sha256::digest(body.as_bytes()))
    );
    let cached = text(&headers, "if-none-match")
        .split(',')
        .map(str::trim)
        .any(|v| v == "*" || v.strip_prefix("W/").unwrap_or(v) == etag);
    let mut response = if cached {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
    };
    response
        .headers_mut()
        .insert(header::ETAG, etag.parse().unwrap());
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=60"),
    );
    cors(response)
}
pub(super) async fn options() -> Response {
    [
        ("access-control-allow-methods", "GET, OPTIONS"),
        ("access-control-allow-headers", "*"),
    ]
    .into_response()
}
