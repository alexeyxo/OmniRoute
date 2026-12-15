use super::*;
use reqwest::Url;
mod menu;
mod wire;

pub(super) fn base_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}
fn invalid(details: Value) -> Response {
    reply(
        400,
        json!({"error":{"message":"Invalid request","details":details}}),
    )
}

pub(super) async fn handle(State(app): State<App>, bytes: Bytes) -> Response {
    if app.server.is_none() {
        return unsupported();
    }
    let Ok(raw) = serde_json::from_slice::<Value>(&bytes) else {
        return invalid(json!([validate::detail("body", "Invalid JSON body")]));
    };
    let mut input = match validate::parse("preview", &raw) {
        Ok(v) => v,
        Err(issues) => return invalid(json!(issues)),
    };
    let prompt = input["prompt"].take();
    let decision = input["decision"].take();
    let ask = prompt.is_string();
    let prepared = app
        .store
        .run(move |db| {
            let enabled = ask && flags::disabled_by_default(db, "COMBO_DECISION_ROUTER_ENABLED")?;
            Ok((menu::build(db, items(&input["models"]))?, enabled))
        })
        .await;
    let (menu, enabled) = match prepared {
        Ok(pair) => pair,
        Err(_) => return reply(500, json!({"error":"Unable to build decision preview"})),
    };
    let mut result = json!({"menu":menu.ids,"generated":menu.generated});
    if let Some(prompt) = prompt.as_str() {
        let skip = if !enabled {
            Some("disabled")
        } else if decision.is_null() {
            Some("not_configured")
        } else if decision["decider"] == "combo-model" {
            Some("live_request_only")
        } else if menu.ids.len() < 2 {
            Some("single_option")
        } else {
            None
        };
        result["test"] = if let Some(reason) = skip {
            json!({"status":"skipped","reason":reason})
        } else {
            wire::decide(&app, &decision, &menu, prompt).await
        };
    }
    reply(200, result)
}
