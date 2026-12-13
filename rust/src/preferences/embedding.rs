use super::*;
use anyhow::{Context, ensure};
use reqwest::Url;
use rusqlite::OptionalExtension;
use std::time::{Duration, Instant};

pub(super) fn endpoint(s: &str) -> Option<Url> {
    let mut url = crate::provider_http::endpoint(s)?;
    let path = url.path().trim_end_matches('/').to_owned();
    if path.ends_with("/embeddings") {
        url.set_path(&path);
    } else if path.ends_with("/v1") {
        url.set_path(&format!("{path}/embeddings"));
    } else {
        url.set_path(&format!("{path}/v1/embeddings"));
    }
    Some(url)
}

async fn generate(url: Url, model: &str, secret: Option<&str>) -> Result<usize> {
    let client = crate::provider_http::client(&url).await?;
    let mut request = client
        .post(url)
        .json(&json!({"model":model,"input":"OmniRoute semantic cache live probe test"}));
    if let Some(token) = secret {
        request = request.bearer_auth(token)
    }
    let mut response = request.send().await?;
    ensure!(response.status().is_success(), "Embedding failed");
    let mut data = vec![];
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= 2 * 1024 * 1024,
            "Oversize embedding"
        );
        data.extend_from_slice(&chunk);
    }
    let result: Value = serde_json::from_slice(&data)?;
    result["data"][0]["embedding"]
        .as_array()
        .filter(|v| !v.is_empty())
        .map(Vec::len)
        .context("Missing embedding")
}
fn text(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn credentials(
    db: &rusqlite::Connection,
    secrets: &dashboard::Secrets,
    body: &Value,
) -> Result<(Option<String>, Option<String>)> {
    let provider = &body["provider"];
    let stored = cache_config::read(db)?;
    let masked = body["apiKey"] == cache_config::MASK;
    let (origin, key) = if masked && stored[cache_config::PROVIDER] == *provider {
        (
            text(&stored[cache_config::BASE]).map(String::from),
            text(&stored[cache_config::KEY]).map(String::from),
        )
    } else {
        let row=db.query_row("SELECT provider_specific_data,api_key FROM provider_connections WHERE provider=? AND is_active!=0 ORDER BY priority,id LIMIT 1",[provider.as_str()],|r|Ok((r.get::<_,Option<String>>(0)?,r.get::<_,Option<String>>(1)?))).optional()?.unwrap_or_default();
        let extra: Value = row
            .0
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        (text(&extra["baseUrl"]).map(String::from), row.1)
    };
    let requested = text(&body["baseUrl"]);
    let same = requested.is_none()
        || requested
            .and_then(endpoint)
            .is_some_and(|url| Some(url) == origin.as_deref().and_then(endpoint));
    let secret = if let Some(s) = text(&body["apiKey"]).filter(|_| !masked) {
        Some(s.to_owned())
    } else if same {
        key.and_then(|s| secrets.decode(s).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    Ok((requested.map(String::from).or(origin), secret))
}
pub(super) async fn probe(State(app): State<App>, raw: axum::body::Bytes) -> Response {
    let data = match cache_config::validate(&raw, true) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let input = data.clone();
    let secrets = app.shared.clone().unwrap();
    let Ok((base, secret)) = app
        .store
        .run(move |db| credentials(db, &secrets, &input))
        .await
    else {
        return failed();
    };
    let fallback = match data["provider"].as_str() {
        Some("lemonade") => "http://localhost:13305",
        Some("ollama-local") => "http://localhost:11434",
        _ => "",
    };
    let Some(url) = endpoint(base.as_deref().unwrap_or(fallback)) else {
        return failed();
    };
    let started = Instant::now();
    let Ok(Ok(dimensions)) = tokio::time::timeout(
        Duration::from_secs(3),
        generate(url, data["model"].as_str().unwrap(), secret.as_deref()),
    )
    .await
    else {
        return failed();
    };
    let mut result =
        json!({"ok":true,"latencyMs":started.elapsed().as_millis(),"dimensions":dimensions});
    if let Some(base) = base {
        result["resolvedBaseUrl"] = json!(base)
    }
    Json(result).into_response()
}
fn failed() -> Response {
    Json(json!({"ok":false,"error":"Failed to generate embedding (empty response or unsupported endpoint)"})).into_response()
}
