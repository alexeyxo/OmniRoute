use super::*;

fn suffix(model: &str) -> Option<(&str, String)> {
    let (base, level) = model.rsplit_once('-')?;
    let level = level.to_ascii_lowercase();
    let lower = base.to_ascii_lowercase();
    let (provider, id) = lower.split_once('/').unwrap_or(("", &lower));
    let accepted = if lower.contains("claude") {
        matches!(level.as_str(), "low" | "medium" | "high" | "xhigh" | "max")
    } else if matches!(
        provider,
        "kimi-coding" | "kimi-coding-apikey" | "kmc" | "kmca"
    ) {
        matches!(level.as_str(), "low" | "medium" | "high" | "none" | "max")
            && matches!(
                id.strip_prefix("kimi-k")
                    .map_or(id.to_owned(), |s| format!("k{s}"))
                    .as_str(),
                "k3" | "k3.1-pro"
                    | "k3.1-pro-highspeed"
                    | "kimi-for-coding"
                    | "kimi-for-coding-highspeed"
            )
    } else if matches!(provider, "codex" | "cx" | "")
        && id.starts_with("gpt-")
        && id.len() > 4
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        match level.as_str() {
            "low" | "medium" | "high" | "none" | "xhigh" => true,
            "max" | "ultra" => SPEC[&level].as_array()?.iter().any(|v| v == id),
            _ => false,
        }
    } else {
        false
    };
    accepted.then_some((base, level))
}

pub(super) fn extract<'a>(model: &'a str, body: &Value) -> (&'a str, String, bool) {
    let (model, suffix) = suffix(model).map_or((model, None), |(m, e)| (m, Some(e)));
    let cfg = &body["generationConfig"];
    let config = cfg.get("thinkingConfig").unwrap_or(&cfg["thinking_config"]);
    let budget = [
        &body["thinking_budget"],
        &body["thinkingBudget"],
        &body["thinking"]["budget_tokens"],
        &body["thinking"]["budgetTokens"],
        &body["reasoning"]["budget_tokens"],
        &body["reasoning"]["budgetTokens"],
        &body["reasoning"]["max_tokens"],
        &config["thinkingBudget"],
        &config["thinking_budget"],
    ]
    .iter()
    .any(|v| v.is_number());
    let fields = [
        body["reasoning"].get("effort"),
        body.get("reasoning_effort"),
        body.get("reasoningEffort"),
        body.get("effort"),
        body["output_config"].get("effort"),
        body.get("thinkingLevel"),
        body.get("thinking_level"),
        config
            .get("thinkingLevel")
            .filter(|v| !v.is_null())
            .or_else(|| config.get("thinking_level")),
    ];
    let explicit = fields.iter().enumerate().find_map(|(i, v)| {
        let v = (*v)?;
        if i >= 5 && v == false {
            return Some("none".to_owned());
        }
        let text = v.as_str()?.trim().to_ascii_lowercase();
        match text.as_str() {
            "low" | "medium" | "high" | "xhigh" | "none" | "max" | "ultra" => Some(text),
            "extra" => Some("xhigh".into()),
            "off" | "disabled" | "false" if i >= 5 => Some("none".into()),
            _ => None,
        }
    });
    let signal = budget || body.get("thinking").is_some() || fields.iter().any(Option::is_some);
    let effort = if let Some(e) = explicit {
        e
    } else if body["thinking"] == false || body["thinking"]["type"] == "disabled" {
        "none".into()
    } else if let Some(e) = suffix {
        e
    } else if signal {
        "signal".into()
    } else if body["reasoning"]["enabled"] == false
        && !body["chat_template_kwargs"]["thinking"].is_boolean()
        && !body["chat_template_kwargs"]["enable_thinking"].is_boolean()
        && cfg.get("thinkingConfig").is_none()
        && cfg.get("thinking_config").is_none()
    {
        "none".into()
    } else {
        "missing".into()
    };
    (model, effort, budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_effort_precedes_suffix_and_budget_is_a_signal() {
        for (source, body, base, level, budget) in [
            ("cx/gpt-5.2-high", json!({}), "cx/gpt-5.2", "high", false),
            (
                "cx/gpt-5.2-max",
                json!({}),
                "cx/gpt-5.2-max",
                "missing",
                false,
            ),
            ("kmca/kimi-k3-max", json!({}), "kmca/kimi-k3", "max", false),
            ("kimi-k3-high", json!({}), "kimi-k3-high", "missing", false),
            (
                "cc/claude-opus-4-high",
                json!({"reasoning":{"effort":"extra"}}),
                "cc/claude-opus-4",
                "xhigh",
                false,
            ),
            (
                "model",
                json!({"reasoning":{"budgetTokens":300}}),
                "model",
                "signal",
                true,
            ),
            (
                "model",
                json!({"reasoning":{"enabled":false}}),
                "model",
                "none",
                false,
            ),
            (
                "model",
                json!({"thinkingLevel":false}),
                "model",
                "none",
                false,
            ),
            (
                "model",
                json!({"reasoning":{"summary":"auto"}}),
                "model",
                "missing",
                false,
            ),
        ] {
            assert_eq!(extract(source, &body), (base, level.to_string(), budget));
        }
    }
}
