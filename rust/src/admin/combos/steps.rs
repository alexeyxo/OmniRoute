use super::*;
use std::collections::HashMap;
use validate::detail;

fn slug(name: &str) -> String {
    static NON_WORD: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new("[^a-z0-9]+").unwrap());
    let lower = name.to_lowercase();
    let raw = NON_WORD.replace_all(&lower, "-");
    let value = raw.trim_matches('-');
    if value.is_empty() {
        "step".into()
    } else {
        value.into()
    }
}
pub(crate) fn step_id(name: &str, kind: &str, i: usize, seed: &str) -> String {
    let mut id = format!("{}-{kind}-{}-{}", slug(name), i + 1, slug(seed));
    id.truncate(200);
    id
}
fn step(input: &Value, name: &str, i: usize, names: &HashSet<String>) -> Option<Value> {
    let text = |k: &str| input[k].as_str().map(str::trim).filter(|v| !v.is_empty());
    let explicit_ref = input["kind"] == "combo-ref";
    let target = if explicit_ref {
        text("comboName")?
    } else if input["kind"] == "provider-wildcard" {
        text("modelPattern")?
    } else {
        input.as_str().map(str::trim).or_else(|| text("model"))?
    };
    if target.is_empty() {
        return None;
    }
    let prefix = target
        .split_once('/')
        .map(|(p, _)| p.trim())
        .filter(|s| !s.is_empty());
    let provider = text("providerId").or_else(|| text("provider")).or(prefix);
    let reference = explicit_ref
        || (input["kind"] != "model"
            && (input.is_string() || provider.is_none())
            && (names.contains(target) || target == name));
    let mut out = json!({"weight":input.get("weight").cloned().unwrap_or(json!(0))});
    let (kind, mut seed) = if reference {
        out["kind"] = json!("combo-ref");
        out["comboName"] = json!(target);
        ("ref", target.to_string())
    } else if input["kind"] == "provider-wildcard"
        || target.split_once('/').is_some_and(|(_, m)| m.contains('*'))
    {
        let p = provider?;
        let pattern = if input["kind"] == "provider-wildcard" {
            target
        } else {
            target.split_once('/')?.1.trim()
        };
        out["kind"] = json!("provider-wildcard");
        out["providerId"] = json!(p);
        out["modelPattern"] = json!(pattern);
        ("wildcard", format!("{p}/{pattern}"))
    } else {
        let model = match provider {
            Some(p) if !target.contains('/') => format!("{p}/{target}"),
            _ => target.into(),
        };
        out["kind"] = json!("model");
        out["model"] = json!(model);
        if let Some(p) = provider {
            out["providerId"] = json!(p)
        }
        if let Some(prompt) = text("prompt") {
            out["prompt"] = json!(prompt)
        }
        if !items(&input["tags"]).is_empty() {
            out["tags"] = input["tags"].clone()
        }
        ("model", model)
    };
    if !reference {
        if let Some(id) = text("connectionId") {
            seed.push(':');
            seed.push_str(id)
        }
        if let Some(v) = input.get("connectionId") {
            out["connectionId"] = v.clone()
        }
        if !items(&input["allowedConnectionIds"]).is_empty() {
            out["allowedConnectionIds"] = input["allowedConnectionIds"].clone()
        }
    }
    if let Some(s) = input.get("schedule") {
        out["schedule"] = s.clone()
    }
    if let Some(label) = text("label") {
        out["label"] = json!(label)
    }
    if kind != "wildcard" && input["fallbackOnlyOnQuotaExhaustion"] == true {
        out["fallbackOnlyOnQuotaExhaustion"] = json!(true)
    }
    out["id"] = json!(
        text("id")
            .map(String::from)
            .unwrap_or_else(|| step_id(name, kind, i, &seed))
    );
    Some(out)
}
fn normalize_list(v: &mut Value, name: &str, names: &HashSet<String>) {
    if let Some(models) = v["models"].as_array() {
        v["models"] = Value::Array(
            models
                .iter()
                .enumerate()
                .filter_map(|(i, m)| step(m, name, i, names))
                .collect(),
        );
    }
    if let Some(fields) = v.get_mut("config").and_then(Value::as_object_mut) {
        for k in [
            "pipelineConcurrency",
            "resetAwareEnabled",
            "resetAwareWindow",
        ] {
            fields.remove(k);
        }
    }
}
pub(super) fn normalize(v: &mut Value, names: &HashSet<String>) {
    let name = v["name"].as_str().unwrap_or_default().to_owned();
    normalize_list(v, &name, names);
    if let Some(routes) = v.get_mut("routes").and_then(Value::as_object_mut) {
        for route in routes.values_mut() {
            normalize_list(route, &name, names)
        }
    }
    v["version"] = json!(2);
}
pub(super) fn targets(v: &Value) -> impl Iterator<Item = &Value> {
    items(&v["models"]).iter().chain(
        v["routes"]
            .as_object()
            .into_iter()
            .flat_map(|routes| routes.values())
            .flat_map(|r| items(&r["models"])),
    )
}
pub(super) fn invariant(v: &Value) -> Option<String> {
    let restricted = |key: &str, name: &str| {
        let opts = items(&v[key]).iter().chain(items(&v["invariant"][key]));
        opts.clone().next().is_some() && !opts.into_iter().any(|p| p == name)
    };
    for (i, m) in targets(v).enumerate() {
        if m["kind"] == "combo-ref" {
            continue;
        }
        let model = m["model"].as_str().unwrap_or_default();
        let p = m["providerId"].as_str().unwrap_or_default();
        let lower = model
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let family = match lower.split('-').next().unwrap_or_default() {
            f
            @ ("gpt" | "claude" | "gemini" | "glm" | "kimi" | "llama" | "minimax" | "mistral") => f,
            "mixtral" => "mistral",
            _ => "",
        };
        if restricted("allowedProviders", p) || restricted("allowedModelFamilies", family) {
            let target = if model.contains('/') {
                model.into()
            } else {
                format!("{p}/{model}")
            };
            return Some(format!(
                "Combo \"{}\" target {} ({target}) violates its invariant",
                v["name"].as_str().unwrap_or_default(),
                i + 1
            ));
        }
    }
    None
}
pub(super) fn graph<'a>(values: impl Iterator<Item = &'a Value>) -> HashMap<&'a str, &'a Value> {
    values
        .filter_map(|v| Some((v["name"].as_str()?, v)))
        .collect()
}
pub(super) fn check_graph(root: &Value, all: &HashMap<&str, &Value>) -> Result<(), String> {
    fn walk<'a>(
        name: &'a str,
        all: &HashMap<&'a str, &'a Value>,
        stack: &mut Vec<&'a str>,
        seen: &mut HashSet<(&'a str, usize)>,
        max: usize,
    ) -> Result<(), String> {
        let Some(v) = all.get(name) else {
            return Ok(());
        };
        if stack.len() > max {
            return Err(format!(
                "Max combo nesting depth ({max}) exceeded at \"{name}\""
            ));
        }
        if stack.contains(&name) {
            return Err(format!("Circular combo reference detected: {name}"));
        }
        if !seen.insert((name, stack.len())) {
            return Ok(());
        }
        stack.push(name);
        for t in targets(v) {
            if let Some(next) = t["comboName"]
                .as_str()
                .or_else(|| t["model"].as_str())
                .or_else(|| t.as_str())
            {
                walk(next, all, stack, seen, max)?
            }
        }
        stack.pop();
        Ok(())
    }
    let max = root["config"]["maxComboDepth"]
        .as_u64()
        .filter(|n| *n > 0)
        .unwrap_or(3)
        .min(10) as usize;
    walk(
        root["name"].as_str().unwrap_or_default(),
        all,
        &mut vec![],
        &mut HashSet::new(),
        max,
    )
}
pub(super) fn tiers(v: &Value) -> Vec<Value> {
    let config = &v["config"]["compositeTiers"];
    let Some(tiers) = config["tiers"].as_object() else {
        return vec![];
    };
    let mut details = vec![];
    let mut owners = HashMap::new();
    let field = |name: &str| format!("config.compositeTiers.tiers.{name}");
    if tiers.is_empty() {
        details.push(detail(
            "config.compositeTiers.tiers",
            "tiers must define at least one tier",
        ))
    }
    for (name, tier) in tiers {
        let id = tier["stepId"].as_str().unwrap_or_default();
        if !items(&v["models"]).iter().any(|m| m["id"] == id) {
            details.push(detail(
                &format!("{}.stepId", field(name)),
                &format!("stepId \"{id}\" does not exist in combo.models"),
            ))
        }
        if let Some(prev) = owners.insert(id, name) {
            details.push(detail(
                &format!("{}.stepId", field(name)),
                &format!("stepId \"{id}\" is already assigned to tier \"{prev}\""),
            ))
        }
        if tier["fallbackTier"] == *name {
            details.push(detail(
                &format!("{}.fallbackTier", field(name)),
                "fallbackTier cannot reference the same tier",
            ))
        }
    }
    if let Some(default) = config["defaultTier"].as_str()
        && !tiers.contains_key(default)
    {
        details.push(detail(
            "config.compositeTiers.defaultTier",
            &format!("defaultTier \"{default}\" does not exist in tiers"),
        ))
    }
    let mut done = HashSet::new();
    for name in tiers.keys() {
        let mut chain = vec![];
        let mut current = name.as_str();
        while let Some(tier) = tiers.get(current) {
            if chain.contains(&current) {
                chain.push(current);
                details.push(detail(
                    &format!("{}.fallbackTier", field(current)),
                    &format!("fallbackTier cycle detected: {}", chain.join(" -> ")),
                ));
                break;
            }
            if !done.insert(current) {
                break;
            }
            chain.push(current);
            let Some(next) = tier["fallbackTier"].as_str() else {
                break;
            };
            if !tiers.contains_key(next) {
                details.push(detail(
                    &format!("{}.fallbackTier", field(current)),
                    &format!("fallbackTier \"{next}\" does not exist in tiers"),
                ));
                break;
            }
            current = next;
        }
    }
    details
}
