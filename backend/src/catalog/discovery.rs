use super::*;
use axum::{Extension, extract::Path};
use std::{collections::HashSet, sync::LazyLock};

static PROVIDERS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/catalog-providers.json"))
        .expect("catalog providers")
});
static COMPATIBLE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)^(?:openai-compatible-(?:chat|responses)-|anthropic-compatible-(?:cc-)?)[a-z0-9_.-]+$").unwrap()
});

pub(crate) fn routes(router: Router<App>, prefix: &str) -> Router<App> {
    router
        .route(
            &format!("{prefix}/models/query"),
            get(query_model)
                .head(probe)
                .post(filters::shortlist)
                .options(preflight),
        )
        .route(
            &format!("{prefix}/providers/{{provider}}/models"),
            get(provider).options(preflight),
        )
        .route(
            &format!("{prefix}/models/{{*id}}"),
            get(by_id).head(probe).options(preflight),
        )
}
async fn preflight() -> Response {
    (
        [
            ("access-control-allow-methods", "GET, OPTIONS"),
            ("access-control-allow-headers", "*"),
        ],
        "",
    )
        .into_response()
}

async fn probe() -> Response {
    ([("content-type", "application/json")], "").into_response()
}

async fn query_model(app: State<App>, policy: Option<Extension<keys::Policy>>) -> Response {
    by_id(app, Path("query".into()), policy).await
}
async fn by_id(
    State(app): State<App>,
    Path(requested): Path<String>,
    policy: Option<Extension<keys::Policy>>,
) -> Response {
    let snapshot = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let data = visible_models(&snapshot, policy.as_deref());
    let lower = requested.to_lowercase();
    let exact = data.iter().find(|m| m["id"] == requested);
    if let Some(row) = exact.or_else(|| {
        data.iter()
            .find(|m| m["id"].as_str().is_some_and(|s| s.to_lowercase() == lower))
    }) {
        return Json(row.clone()).into_response();
    }
    (StatusCode::NOT_FOUND,Json(json!({"error":{"message":format!("The model '{requested}' does not exist"),"type":"invalid_request_error","code":"model_not_found"}}))).into_response()
}

fn service(
    db: &rusqlite::Connection,
    name: &str,
    speech: bool,
    policy: Option<&keys::Policy>,
) -> Result<Vec<Value>> {
    let mut models = dashboard::values(db, "serviceModels")?
        .remove(name)
        .unwrap_or_default();
    let mut items = Vec::new();
    for row in models.as_array_mut().into_iter().flatten() {
        if row["available"] == false || (speech && row["subtype"] != "speech") {
            continue;
        }
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        if policy.is_some_and(|p| {
            !p.connections.is_empty()
                || p.provider.as_ref().is_some_and(|v| v != name)
                || p.groups.as_ref().is_some_and(|g| !g.target(name, name, id))
                || !(p.allows(id) || p.allows(&format!("{name}/{id}")))
        }) {
            continue;
        }
        if row.get("object").is_none() {
            row["object"] = json!("model");
        }
        if row.get("owned_by").is_none() {
            row["owned_by"] = json!(name);
        }
        row["parent"] = Value::Null;
        items.push(row.take());
    }
    Ok(items)
}

fn scoped(
    data: Vec<Value>,
    owners: &[&str],
    speech_only: bool,
    speech_id: Option<&str>,
) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for mut row in data {
        if !row["owned_by"]
            .as_str()
            .is_some_and(|v| owners.contains(&v))
        {
            continue;
        }
        if speech_only && (row["type"] != "audio" || row["subtype"] != "speech") {
            continue;
        }
        let full = row["id"].as_str().unwrap_or_default();
        let id = row["root"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                full.split_once('/')
                    .filter(|(prefix, _)| owners.contains(prefix))
                    .map_or(full, |(_, id)| id)
            })
            .to_owned();
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        if speech_only {
            row["qualifiedId"] =
                json!(speech_id.map_or_else(|| full.to_owned(), |name| format!("{name}/{id}")));
        }
        row["id"] = json!(id);
        row["parent"] = Value::Null;
        items.push(row);
    }
    items
}
async fn provider(
    State(app): State<App>,
    Path(raw): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
    policy: Option<Extension<keys::Policy>>,
) -> Response {
    let speech = q
        .iter()
        .find(|(k, _)| k == "subtype")
        .is_some_and(|(_, v)| v == "speech");
    if matches!(raw.as_str(), "9router" | "cliproxyapi") {
        return match app
            .store
            .run(move |db| service(db, &raw, speech, policy.as_deref()))
            .await
        {
            Ok(data) => Json(json!({"object":"list","data":data})).into_response(),
            Err(e) => internal(e),
        };
    }
    let entry = &PROVIDERS[&raw];
    if entry.is_null() && !COMPATIBLE.is_match(&raw) {
        return (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":format!("Unknown provider: {raw}"),"type":"invalid_request_error","code":"invalid_provider"}}))).into_response();
    }
    let snapshot = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    if snapshot
        .settings
        .get("exposeCombosOnly")
        .is_some_and(|v| v == true)
    {
        return Json(json!({"object":"list","data":[]})).into_response();
    }
    let id = entry["id"].as_str().unwrap_or(&raw);
    let mut owners = vec![id, entry["alias"].as_str().unwrap_or(id)];
    if entry.is_null() {
        for p in snapshot.routes.providers.iter().filter(|p| p.id == raw) {
            owners.push(&p.alias);
        }
    }
    let speech_id = entry["speech"].as_str().filter(|_| speech);
    owners.extend(speech_id);
    let data = scoped(
        visible_models(&snapshot, policy.as_deref()),
        &owners,
        speech,
        speech_id,
    );
    Json(json!({"object":"list","data":data})).into_response()
}
#[test]
fn qualified_voice_models_prefer_root_and_skip_other_modalities() {
    let list = vec![
        json!({"id":"speech/x","owned_by":"speech","type":"audio","subtype":"speech","root":"voice"}),
        json!({"id":"provider/voice","owned_by":"provider","type":"audio","subtype":"speech"}),
        json!({"id":"provider/input","owned_by":"provider","type":"audio","subtype":"transcription"}),
    ];
    let rows = scoped(list, &["provider", "speech"], true, Some("speech"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "voice");
    assert_eq!(rows[0]["qualifiedId"], "speech/voice");
}

// Only project rows which have already passed the caller's key and connection
// filters. Compatible nodes publish the configured prefix, not their storage ID.
pub(crate) fn enrich(
    s: &Snapshot,
    mut rows: Vec<Value>,
    policy: Option<&keys::Policy>,
) -> Vec<Value> {
    let mut mirrors = Vec::new();
    let mut owners = HashSet::new();
    for p in &s.routes.providers {
        if p.custom_listing.is_empty() || !owners.insert(&p.id) {
            continue;
        }
        let mut custom = BTreeMap::new();
        rows.retain_mut(|row| {
            if row["owned_by"] != p.id {
                return true;
            }
            if row["parent"].is_null() {
                custom.insert(
                    row["root"].as_str().unwrap_or_default().to_owned(),
                    row.take(),
                );
            }
            false
        });
        for (model, mirror) in &p.custom_listing {
            let Some(mut row) = custom.remove(model) else {
                continue;
            };
            let meta = &p.compat[model];
            let leaf = model.rsplit('/').next().unwrap_or(model);
            let mut chars = leaf.chars();
            let title = chars
                .next()
                .map(|ch| format!("{}{}", ch.to_uppercase(), chars.as_str()))
                .unwrap_or_default();
            row["name"] = json!(format!("{}/{title}", p.alias));
            row["owned_by"] = json!(p.alias);
            row["custom"] = json!(true);
            row["context_length"] = json!(
                meta["inputTokenLimit"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .unwrap_or(128000)
            );
            if let Some(n) = meta["outputTokenLimit"].as_u64().filter(|n| *n > 0) {
                row["max_output_tokens"] = json!(n);
            }
            row["capabilities"] = json!({"tool_calling":meta["supportsTools"].as_bool().unwrap_or(true),"reasoning":meta["supportsReasoning"].as_bool().unwrap_or(true)});
            if meta["supportsVision"] == true {
                row["capabilities"]["vision"] = json!(true);
                for key in ["file_input", "audio_input", "video_input"] {
                    row["capabilities"][key] = json!(false);
                }
                row["input_modalities"] = json!(["text", "image"]);
                row["output_modalities"] = json!(["text"]);
            }
            if let Some(data) = s.capabilities.get(&format!("{}/{model}", p.id)) {
                super::overrides::apply(&mut row, data);
            }
            if *mirror {
                let full = format!("{}/{model}", p.alias);
                let id = format!("claude/{full}");
                if policy.is_none_or(|k| k.allows(&id)) {
                    let mut alias = row.clone();
                    alias["id"] = json!(id);
                    alias["root"] = json!(leaf);
                    alias["display_name"] = json!(format!("{full} (OmniRoute)"));
                    alias["name"] = json!(format!("claude/{title}"));
                    mirrors.push(alias);
                }
            }
            rows.push(row);
        }
    }
    if !s.capabilities.is_empty() {
        for row in &mut rows {
            if row["custom"] == true || row["owned_by"] == "combo" {
                continue;
            }
            let Some(owner) = row["owned_by"].as_str() else {
                continue;
            };
            let Some(model) = row["root"].as_str() else {
                continue;
            };
            if let Some(data) = s.capabilities.get(&format!("{owner}/{model}")) {
                super::overrides::apply(row, data);
            }
        }
    }
    let mut seen = rows
        .iter()
        .filter_map(|v| v["id"].as_str().map(String::from))
        .collect::<HashSet<_>>();
    rows.extend(
        mirrors
            .into_iter()
            .filter(|m| seen.insert(m["id"].as_str().unwrap_or_default().to_owned())),
    );
    rows
}
