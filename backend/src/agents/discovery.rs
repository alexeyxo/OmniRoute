use super::*;
use std::sync::LazyLock;
pub(crate) static DATA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/a2a.json")).expect("release catalog")
});

pub(super) fn card(base: &str, v1: bool) -> Value {
    let mut card = DATA["metadata"].clone();
    let url = format!("{base}/a2a");
    card["url"] = json!(url);
    let security = json!({"schemes":["api-key"],"apiKeyHeader":"Authorization"});
    if v1 {
        card["security"] = security;
        card["defaultInputModes"] = json!(["text/plain"]);
        card["defaultOutputModes"] = json!(["text/plain"]);
        card["supportedInterfaces"] = json!(["1.0", "0.3"].map(
            |version| json!({"protocolVersion":version,"url":url,"protocolBinding":"JSONRPC"})
        ));
    } else {
        card["authentication"] = security
    }
    card
}

pub(super) async fn serve(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let base = env::var("OMNIROUTE_BASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let port = app.server.as_ref().unwrap().port;
            // Only echo a parsed loopback authority, never untrusted forwarding headers.
            let host = headers
                .get("host")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())
                .filter(|a| matches!(a.host(), "localhost" | "127.0.0.1" | "[::1]"));
            host.map_or_else(
                || format!("http://127.0.0.1:{port}"),
                |h| format!("http://{h}"),
            )
        });
    (
        [("cache-control", "public, max-age=3600")],
        Json(card(&base, uri.path().ends_with("agent-card.json"))),
    )
        .into_response()
}

pub(super) fn catalog() -> (String, Value) {
    let catalog = DATA["catalog"].as_array().unwrap();
    let totals = &DATA["totals"];
    let mut text = format!(
        "# OmniRoute Agent Skills Catalog\n\nTotal: {} skills ({} API + {} CLI + {} config)\n\n| ID | Name | Category | Area | Endpoints/Commands | Raw URL |\n| --- | --- | --- | --- | --- | --- |",
        catalog.len(),
        totals[0],
        totals[1],
        totals[2]
    );
    let mut coverage = catalog::report();
    let generated = coverage
        .as_object_mut()
        .unwrap()
        .remove("generatedAt")
        .unwrap();
    coverage.as_object_mut().unwrap().remove("totalSkills");
    // The A2A skill keeps fixed category totals even when the web catalog grows.
    coverage["api"]["total"] = json!(23);
    coverage["cli"]["total"] = json!(21);
    coverage["config"]["total"] = json!(1);
    for skill in catalog {
        let field = |k: &str| skill[k].as_str().unwrap_or_default();
        let actions = skill[if field("category") == "api" {
            "endpoints"
        } else {
            "cliCommands"
        }]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
        let id = field("id");
        let category = field("category");
        text.push_str(&format!(
            "\n| {id} | {} | {category} | {} | {} | {} |",
            field("name"),
            field("area"),
            if actions.is_empty() { "—" } else { &actions },
            field("rawUrl")
        ));
    }
    (
        text,
        json!({"coverage":coverage,"totalSkills":catalog.len(),"generatedAt":generated,"source":"agent-skills-catalog"}),
    )
}

fn capability(query: &str, meta: &Value) -> String {
    if let Some(v) = meta["capability"].as_str().filter(|v| !v.trim().is_empty()) {
        return v.to_lowercase();
    }
    for (word, kind) in [
        ("image", "images"),
        ("vision", "images"),
        ("video", "video"),
        ("audio", "audio"),
        ("transcription", "audio"),
        ("speech", "audio"),
        ("embed", "embeddings"),
        ("rerank", "rerank"),
        ("search", "search"),
        ("web", "search"),
        ("local", "local"),
        ("self-hosted", "local"),
    ] {
        if query.contains(word) {
            return kind.into();
        }
    }
    "chat".into()
}

pub(super) fn providers(db: &Connection, query: &str, meta: &Value) -> Result<(String, Value)> {
    let kind = capability(query, meta);
    let health = resilience::health(db)?;
    let mut configured = BTreeMap::new();
    for row in rows(
        db,
        "SELECT provider,MAX(COALESCE(is_active,1)) active FROM provider_connections GROUP BY provider",
        [],
    )? {
        if let Some(id) = row["provider"].as_str() {
            configured.insert(id.to_owned(), row["active"] == 1 || row["active"] == true);
        }
    }
    let mut candidates = vec![];
    let mut count = 0;
    for provider in DATA["providers"].as_array().unwrap() {
        if !provider["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == &kind)
        {
            continue;
        }
        let id = provider["id"].as_str().unwrap();
        let active = configured.get(id).copied().unwrap_or(false);
        let known = configured.contains_key(id);
        if known {
            count += 1;
        }
        let (state, bonus) = match health[id]["state"].as_str() {
            Some("CLOSED") => ("healthy", 20),
            Some("HALF_OPEN") => ("recovering", 5),
            None => ("unknown", 0),
            _ => ("down", -100),
        };
        let score = provider["modelCount"].as_i64().unwrap_or_default().min(25)
            + bonus
            + if active { 30 } else { 0 }
            + if known { 20 } else { 0 };
        let mut candidate = provider.clone();
        candidate["active"] = json!(active);
        candidate["configured"] = json!(known);
        candidate["health"] = json!(state);
        candidates.push((score, candidate));
    }
    candidates.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let total = candidates.len();
    let top = candidates
        .into_iter()
        .take(10)
        .map(|(_, v)| v)
        .collect::<Vec<_>>();
    let first = top.first().unwrap_or(&Value::Null);
    let mut text = if top.is_empty() {
        format!("No providers matched capability: {kind}")
    } else {
        format!(
            "Provider discovery for capability: {kind}\nRecommended provider: {} ({})\n",
            first["name"].as_str().unwrap(),
            first["id"].as_str().unwrap()
        )
    };
    for (i, row) in top.iter().enumerate() {
        text.push_str(&format!(
            "\n{}. {} ({}) - {}, {}, {} catalog models",
            i + 1,
            row["name"].as_str().unwrap(),
            row["id"].as_str().unwrap(),
            row["health"].as_str().unwrap(),
            if row["configured"] == true {
                "configured"
            } else {
                "not configured"
            },
            row["modelCount"]
        ));
    }
    Ok((
        text,
        json!({"capability":kind,"totalCandidates":total,"configuredCandidates":count,"recommendedProvider":first["id"],"candidates":top}),
    ))
}
