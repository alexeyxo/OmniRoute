//! Read-only assistant commands. CLI execution and changes to credentials are not delegated to chat.
use super::*;
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    let Some(messages) = i.v["messages"].as_array().filter(|a| {
        !a.is_empty()
            && a.iter().all(|m| {
                matches!(m["role"].as_str(), Some("user" | "assistant" | "system"))
                    && m["content"].as_str().is_some_and(|s| !s.is_empty())
            })
    }) else {
        return status(400, relay::error_body(400, "Invalid request"));
    };
    let last = messages.last().unwrap();
    if last["role"] != "user" {
        return ok(json!({"message":"No user message found."}));
    }
    let q = last["content"].as_str().unwrap().trim().to_lowercase();
    if q.is_empty() {
        return ok(json!({"message":"Please provide a message."}));
    }
    let any = |terms: &[&str]| terms.iter().any(|s| q.contains(s));
    if q.contains("list") {
        let (name, kind, empty, list) = if any(&["provider", "connection", "account"]) {
            (
                "listProviders",
                "provider(s) configured",
                "No provider connections found.",
                rows(
                    db,
                    "SELECT id,name,auth_type,is_active FROM provider_connections ORDER BY priority",
                    [],
                )?,
            )
        } else if q.contains("combo") {
            (
                "listCombos",
                "combo(s) configured",
                "No combos configured. Create one with createCombo.",
                rows(
                    db,
                    "SELECT name,json_extract(data,'$.strategy') strategy,json_array_length(data,'$.models') targets,coalesce(json_extract(data,'$.isActive'),1) is_active FROM combos ORDER BY sort_order",
                    [],
                )?,
            )
        } else if q.contains("key") && !q.contains("group") {
            (
                "listApiKeys",
                "API key(s)",
                "No API keys configured.",
                rows(db, "SELECT id,name,is_active,scopes FROM api_keys", [])?,
            )
        } else {
            return ok(json!({"message":CATALOG["copilot"]["help"]}));
        };
        let mut result = if list.is_empty() {
            empty.to_owned()
        } else {
            format!("**{} {kind}**\n\n", list.len())
        };
        for row in list {
            let text = |k: &str| row[k].as_str().unwrap_or_default();
            let icon = if row["isActive"] == 1 || row["isActive"] == true {
                "✅"
            } else {
                "⛔"
            };
            let detail = match name {
                "listCombos" => format!(
                    "strategy: `{}` — {} target(s)",
                    text("strategy"),
                    row["targets"].as_i64().unwrap_or_default()
                ),
                "listProviders" => format!("`{}` ({})", text("id"), text("authType")),
                _ => format!("`{}` — {}", text("id"), text("scopes")),
            };
            result.push_str(&format!("{icon} **{}** — {detail}\n", text("name")));
        }
        return ok(json!({"message":result,"toolCalls":[{"name":name,"args":{},"result":result}]}));
    }
    let topic = if any(&[
        "architecture",
        "arquitectura",
        "pipeline",
        "request flow",
        "request path",
    ]) {
        "architecture"
    } else if any(&["combo", "routing", "strategy", "estrategia"]) {
        "routing"
    } else if any(&["provider", "proveedor"]) {
        "provider"
    } else if any(&[
        "debug", "error", "fail", "fallo", "problema", "issue", "crash", "log",
    ]) {
        "debug"
    } else if any(&[
        "codigo",
        "código",
        "codebase",
        "cómo funciona",
        "how does",
        "where is",
        "dónde está",
    ]) {
        "codebase"
    } else if any(&["help", "ayuda", "commands"]) {
        "help"
    } else {
        "unknown"
    };
    ok(json!({"message":CATALOG["copilot"][topic]}))
}
