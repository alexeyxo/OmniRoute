use super::*;
use std::collections::HashSet;

fn child(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}
fn issue(path: &str, message: &str) -> Value {
    json!({"path":path,"code":"INVALID_FIELD","message":message,"blocking":true})
}

// Walk the pinned, ordered Zod metadata. Reject unknown properties at every depth,
// including inside rules. A submitted policy must never store extra credential fields.
fn visit(s: &Value, input: Option<&Value>, path: &str, issues: &mut Vec<Value>) -> Value {
    let value = input.unwrap_or(&Value::Null);
    if s["policy"] == true {
        return visit(&SPEC["policy"], input, path, issues);
    }
    if let Some(choices) = s["anyOf"].as_array() {
        if input.is_some() && value.is_null() {
            return Value::Null;
        }
        return visit(&choices[0], input, path, issues);
    }
    if let Some(choices) = s["oneOf"].as_array() {
        if !value.is_object() {
            issues.push(issue(
                path,
                &validation::field(&json!({"type":"object"}), input).unwrap_err(),
            ));
            return Value::Null;
        }
        if let Some(choice) = choices
            .iter()
            .find(|c| c["properties"][0][1]["const"] == value["mode"])
        {
            return visit(choice, input, path, issues);
        }
        issues.push(issue(&child(path, "mode"), "Invalid input"));
        return Value::Null;
    }
    if let Some(expected) = s.get("const") {
        if value != expected {
            issues.push(issue(path, &format!("Invalid input: expected {expected}")));
        }
        return value.clone();
    }
    if let Some(fields) = s["properties"].as_array()
        && let Some(obj) = value.as_object()
    {
        let mut out = json!({});
        for pair in fields {
            let key = pair[0].as_str().unwrap();
            let spec = &pair[1];
            if !obj.contains_key(key) {
                if let Some(default) = spec.get("default") {
                    out[key] = default.clone();
                    continue;
                }
                if !s["required"]
                    .as_array()
                    .is_some_and(|a| a.contains(&pair[0]))
                {
                    continue;
                }
            }
            out[key] = visit(spec, obj.get(key), &child(path, key), issues);
        }
        let extra: Vec<_> = obj
            .keys()
            .filter(|k| !fields.iter().any(|f| f[0] == k.as_str()))
            .map(|k| format!("\"{k}\""))
            .collect();
        if s["additionalProperties"] == false && !extra.is_empty() {
            issues.push(issue(
                path,
                &format!(
                    "Unrecognized key{}: {}",
                    if extra.len() > 1 { "s" } else { "" },
                    extra.join(", ")
                ),
            ));
        }
        return out;
    }
    let trimmed;
    let input = if let Some(text) = value.as_str()
        && s["type"] == "string"
        && s.get("enum").is_none()
        && s["format"] != "uuid"
        && !path.contains(".accessSchedule.")
    {
        trimmed = json!(text.trim());
        Some(&trimmed)
    } else {
        input
    };
    if let Some(items) = value.as_array()
        && s["type"] == "array"
    {
        let out: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, v)| visit(&s["items"], Some(v), &child(path, &i.to_string()), issues))
            .collect();
        if let Err(e) = validation::field(s, input) {
            issues.push(issue(
                path,
                if path.ends_with(".accessSchedule.days") && items.is_empty() {
                    "At least one day is required"
                } else {
                    &e
                },
            ));
        }
        return Value::Array(out);
    }
    match validation::field(s, input) {
        Ok(v) => {
            if let (Some(pattern), Some(text)) = (s["pattern"].as_str(), v.as_str())
                && !regex::Regex::new(pattern)
                    .expect("embedded pattern")
                    .is_match(text)
            {
                let msg = if s["format"] == "uuid" {
                    "Invalid UUID"
                } else {
                    "Time must be in HH:MM format"
                };
                issues.push(issue(path, msg));
            }
            v
        }
        Err(e) => {
            issues.push(issue(
                path,
                if path == "name" && e.starts_with("Too small") {
                    "Name is required"
                } else {
                    &e
                },
            ));
            Value::Null
        }
    }
}

fn rules(policy: &Value, errors: &mut Vec<Value>) {
    let k = &policy["key"];
    if k["modelAccessMode"] == "all" && k["allowedModels"] != json!([]) {
        errors.push(issue(
            "policy.key.allowedModels",
            "allowedModels must be empty when modelAccessMode is 'all'",
        ));
    }
    let allowed = k["allowedConnections"].as_array().unwrap();
    if allowed.is_empty()
        && k["scopes"]
            .as_array()
            .unwrap()
            .contains(&json!("lease:exclusive"))
    {
        errors.push(issue(
            "policy.key.allowedConnections",
            "lease:exclusive requires explicit allowedConnections",
        ));
    }
    if !allowed.is_empty()
        && k["preferredConnections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| !allowed.contains(v))
    {
        errors.push(issue(
            "policy.key.preferredConnections",
            "preferredConnections must be a subset of allowedConnections",
        ));
    }
    let related = &policy["related"];
    for (i, v) in related["tokenLimits"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        if v["tokenLimit"] == 0 && !matches!(v["metric"].as_str(), Some("input" | "output")) {
            errors.push(issue(
                &format!("policy.related.tokenLimits.{i}.tokenLimit"),
                "A total token limit must be greater than zero",
            ));
        }
        if v["scopeType"] != "global" && v["scopeValue"] == "" {
            errors.push(issue(
                &format!("policy.related.tokenLimits.{i}.scopeValue"),
                "scopeValue is required unless scopeType is 'global'",
            ));
        }
    }
    for (i, v) in related["reasoningRules"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let mut rule = v.clone();
        rule["apiKeyId"] = json!("key-template-placeholder");
        for err in reasoning::rule_conditions(&rule) {
            errors.push(issue(
                &format!(
                    "policy.related.reasoningRules.{i}.{}",
                    err["field"].as_str().unwrap()
                ),
                err["message"].as_str().unwrap(),
            ));
        }
    }
    for (key, msg) in [
        ("groupIds", "Duplicate group membership"),
        (
            "tokenLimits",
            "Duplicate token limit for the same scope and window",
        ),
        (
            "autoCandidateOverrides",
            "Duplicate auto-candidate override",
        ),
    ] {
        let mut seen = HashSet::new();
        for (i, v) in related[key].as_array().unwrap().iter().enumerate() {
            let id = match key {
                "groupIds" => v.clone(),
                "tokenLimits" => json!([
                    v["scopeType"],
                    if v["scopeType"] == "global" {
                        ""
                    } else {
                        v["scopeValue"].as_str().unwrap()
                    },
                    v["resetInterval"],
                    v["metric"].as_str().unwrap_or("total")
                ]),
                _ => json!([v["autoChannel"], v["connectionId"]]),
            };
            if !seen.insert(id) {
                errors.push(issue(&format!("policy.related.{key}.{i}"), msg));
            }
        }
    }
}

pub(super) fn parse(kind: &str, body: &Value) -> Result<Value, Vec<Value>> {
    let mut errors = vec![];
    let policy_only = kind == "policy";
    let mut value = visit(
        &SPEC[kind],
        Some(body),
        if policy_only { "policy" } else { "" },
        &mut errors,
    );
    if errors.is_empty() {
        if policy_only {
            rules(&value, &mut errors);
        } else if let Some(p) = value.get("policy") {
            rules(p, &mut errors);
        }
        if kind == "access"
            && !["add", "remove"].iter().any(|op| {
                ["models", "combos"]
                    .iter()
                    .any(|field| value[*op][*field].as_array().is_some_and(|a| !a.is_empty()))
            })
        {
            errors.push(issue(
                "add",
                "At least one non-empty list of models or combos must be provided to add or remove",
            ));
        }
        if kind == "create" {
            if value.get("fromKeyId").is_some() == value.get("policy").is_some() {
                errors.push(issue(
                    "policy",
                    "Provide exactly one of policy or fromKeyId",
                ));
            }
            if value.get("acknowledge").is_some() && value.get("fromKeyId").is_none() {
                errors.push(issue(
                    "acknowledge",
                    "acknowledge is only accepted with fromKeyId",
                ));
            }
        }
        if kind == "update" && value.as_object().unwrap().len() == 1 {
            errors.push(issue("", "No fields to update"));
        }
    }
    if errors.is_empty() {
        Ok(value.take())
    } else {
        Err(errors)
    }
}
