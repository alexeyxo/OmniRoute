pub(super) mod generate;
// Management API for the curated release catalog. All paths and remote URLs
// originate from the embedded registry, never from a request parameter.
use super::*;
use anyhow::Context;
use axum::extract::Path;
use discovery::DATA;
use std::path::PathBuf;

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn entries() -> &'static [Value] {
    DATA["catalog"].as_array().unwrap()
}
fn file(id: &str) -> Option<PathBuf> {
    let root = PathBuf::from("skills");
    let dir = root.join(id);
    let path = dir.join("SKILL.md");
    if !root.symlink_metadata().ok()?.is_dir()
        || !dir.symlink_metadata().ok()?.is_dir()
        || !path.symlink_metadata().ok()?.is_file()
    {
        return None;
    }
    Some(path)
}
pub(crate) fn report() -> Value {
    let mut result = json!({});
    let mut total = 0;
    for (i, category) in ["api", "cli", "config"].iter().enumerate() {
        let have = entries()
            .iter()
            .filter(|s| s["category"] == *category && file(s["id"].as_str().unwrap()).is_some())
            .count();
        result[*category] = json!({"total":DATA["totals"][i],"have":have});
        total += have;
    }
    result["totalSkills"] = json!(total);
    result["generatedAt"] = json!(now());
    result
}
pub(super) async fn coverage() -> Json<Value> {
    Json(report())
}

fn fail(status: StatusCode, message: &str) -> Response {
    let (kind, code) = match status {
        StatusCode::NOT_FOUND => ("invalid_request_error", "model_not_found"),
        StatusCode::BAD_GATEWAY => ("server_error", "bad_gateway"),
        _ => ("invalid_request_error", "bad_request"),
    };
    (
        status,
        Json(json!({"error":{"message":message,"type":kind,"code":code}})),
    )
        .into_response()
}
pub(crate) async fn list(Query(q): Query<Vec<(String, String)>>) -> Response {
    let arg = |name: &str| q.iter().find(|(key, _)| key == name).map(|p| p.1.as_str());
    let category = arg("category");
    if category.is_some_and(|v| !matches!(v, "api" | "cli" | "config")) {
        return fail(
            StatusCode::BAD_REQUEST,
            r#"Invalid option: expected one of "api"|"cli"|"config""#,
        );
    }
    let area = arg("area").filter(|s| !s.is_empty());
    let skills = entries()
        .iter()
        .filter(|s| {
            category.is_none_or(|c| s["category"] == c) && area.is_none_or(|a| s["area"] == a)
        })
        .collect::<Vec<_>>();
    Json(json!({"skills":skills,"count":skills.len(),"coverage":report()})).into_response()
}
fn find(id: &str) -> Option<&'static Value> {
    entries().iter().find(|s| s["id"] == id)
}
fn missing(id: &str) -> Response {
    fail(StatusCode::NOT_FOUND, &format!("Skill not found: {id}"))
}
pub(super) async fn detail(Path(id): Path<String>) -> Response {
    find(&id).map_or_else(|| missing(&id), |v| Json(v).into_response())
}

fn frontmatter(raw: &str) -> (&str, &str, &str) {
    let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    else {
        return ("", "", raw);
    };
    let Some((yaml, body)) = rest
        .split_once("\n---\n")
        .or_else(|| rest.split_once("\n---\r\n"))
    else {
        return ("", "", raw);
    };
    let field = |prefix: &str| {
        yaml.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or_default()
            .trim()
            .trim_matches(['\'', '"'])
    };
    (field("name:"), field("description:"), body)
}
fn render(raw: String) -> String {
    let (name, description, body) = frontmatter(&raw);
    if name.is_empty() {
        return body.to_owned();
    }
    format!(
        "---\nname: {name}\ndescription: {}\n---\n{body}",
        description
    )
}

async fn fallback(skill: &Value) -> Option<String> {
    let url = reqwest::Url::parse(skill["rawUrl"].as_str()?).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("raw.githubusercontent.com") {
        return None;
    }
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let mut response = http.get(url).send().await.ok()?.error_for_status().ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = vec![];
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).ok()
}
async fn markdown(skill: &Value) -> Option<(&'static str, String)> {
    if let Some(path) = file(skill["id"].as_str()?)
        && let Ok(text) = tokio::fs::read_to_string(path).await
    {
        return Some(("filesystem", text));
    }
    fallback(skill).await.map(|v| ("github", v))
}
pub(crate) async fn skill(id: &str) -> Result<Value> {
    let mut skill = find(id).context("Skill not found")?.clone();
    let (source, text) = markdown(&skill).await.context("Skill unavailable")?;
    let (name, description, body) = frontmatter(&text);
    skill["markdown"] = json!({"id":id,"frontmatter":{"name":name,"description":description},"body":body,"source":source,"fetchedAt":now()});
    Ok(skill)
}
pub(super) async fn raw(Path(id): Path<String>) -> Response {
    let Some(skill) = find(&id) else {
        return missing(&id);
    };
    let Some((source, text)) = markdown(skill).await else {
        return fail(
            StatusCode::BAD_GATEWAY,
            "Upstream fetch failed — try again later",
        );
    };
    (
        [
            ("content-type", "text/markdown; charset=utf-8"),
            ("cache-control", "public, max-age=3600"),
            ("x-skill-source", source),
            ("x-skill-fetched-at", &now()),
        ],
        render(text),
    )
        .into_response()
}
