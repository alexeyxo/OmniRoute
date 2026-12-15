use super::*;
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use regex::Regex;
use std::sync::LazyLock;

pub(super) fn agent(headers: &HeaderMap, strict: bool) -> bool {
    static THIRD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)(?:^|[^a-z0-9])(?:kilo[- ]?code|roo[- ]?code|cline|opencode|aider)(?:$|[^a-z0-9])"
    ).unwrap()
    });
    let signal = |key| {
        text(headers, key)
            .chars()
            .take(200)
            .collect::<String>()
            .to_ascii_lowercase()
    };
    let ua = signal("user-agent");
    let referer = signal("referer");
    if THIRD.is_match(&ua)
        || THIRD.is_match(&signal("x-title"))
        || THIRD.is_match(referer.split(['?', '#']).next().unwrap_or_default())
    {
        return true;
    }
    strict
        && ![
            "claude-code/",
            "claude-cli/",
            "anthropic/",
            "asyncanthropic/",
            "anthropic-typescript/",
            "anthropic-python/",
        ]
        .iter()
        .any(|prefix| ua.starts_with(prefix))
        && !(signal("x-app") == "cli"
            && (!signal("anthropic-beta").is_empty() || ua.contains("claude")))
}

fn collect<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::Array(entries) => {
            for part in entries {
                collect(part, out);
            }
        }
        Value::Object(_) => {
            if let Some(s) = v["text"].as_str() {
                out.push(s);
            }
            collect(&v["content"], out);
        }
        Value::String(s) => out.push(s),
        _ => {}
    }
}

fn scan_text(body: &Value) -> String {
    let mut parts = Vec::new();
    for field in [
        "messages",
        "input",
        "system",
        "prompt",
        "instructions",
        "query",
        "documents",
    ] {
        collect(&body[field], &mut parts);
    }
    let text = parts.join("\n");
    if text.len() <= 16384 {
        return text;
    }
    let units: Vec<_> = text.encode_utf16().collect();
    if units.len() <= 16384 {
        return text;
    }
    format!(
        "{}\n[GAP]\n{}",
        String::from_utf16_lossy(&units[..8188]),
        String::from_utf16_lossy(&units[units.len() - 8189..])
    )
}

fn decoded(source: &str) -> Vec<String> {
    static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:[a-fA-F0-9]{2}){12,}").unwrap());
    static B64: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/_-]{24,}={0,2}").unwrap());
    static ESC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:%[a-fA-F0-9]{2})+").unwrap());
    let mut out = Vec::new();
    if source.contains('%') {
        let unescaped = ESC.replace_all(source, |m: &regex::Captures| {
            hex::decode(m[0].replace('%', ""))
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_else(|| m[0].to_owned())
        });
        if unescaped != source {
            out.push(unescaped.into_owned());
        }
    }
    let hex = HEX
        .find_iter(source)
        .filter_map(|m| hex::decode(m.as_str()).ok());
    let b64 = B64.find_iter(source).filter_map(|m| {
        STANDARD_NO_PAD
            .decode(
                m.as_str()
                    .trim_end_matches('=')
                    .replace('-', "+")
                    .replace('_', "/"),
            )
            .ok()
    });
    out.extend(
        hex.chain(b64)
            .filter_map(|bytes| String::from_utf8(bytes).ok())
            .filter(|s| {
                !s.trim().is_empty() && !s.chars().any(|c| c.is_control() && !c.is_whitespace())
            }),
    );
    out
}

pub(crate) fn detections(body: &Value) -> Option<usize> {
    static RULES: LazyLock<Vec<(Regex, bool)>> = LazyLock::new(|| {
        let mut rules: Vec<(String, String)> =
            serde_json::from_str(include_str!("../../../schema/relay-rules.json")).unwrap();
        rules.push((r"\bsystem\s*:\s*override\b".into(), "high".into()));
        rules.push((r"```+\s*system\b".into(), "high".into()));
        rules
            .into_iter()
            .map(|(s, severity)| (Regex::new(&format!("(?i){s}")).unwrap(), severity == "high"))
            .collect()
    });
    let text = scan_text(body);
    let first = decoded(&text);
    let second: Vec<_> = first.iter().flat_map(|s| decoded(s)).collect();
    let mut count = 0;
    let mut block = false;
    let medium = matches!(
        var("INPUT_SANITIZER_BLOCK_THRESHOLD").as_deref(),
        Some("medium" | "low")
    );
    for (i, (rule, high)) in RULES.iter().enumerate() {
        let direct = rule.is_match(&text);
        let hidden = i < 7 && i != 5 && first.iter().chain(&second).any(|s| rule.is_match(s));
        count += usize::from(direct) + usize::from(hidden);
        block |= (direct || hidden) && (*high || medium);
    }
    block.then_some(count)
}

pub(super) fn validate(body: &Value) -> Option<String> {
    let wrong = |key: &str, kind: &str| {
        format!(
            "Invalid input: expected {kind}, received {}",
            validation::kind(body.get(key))
        )
    };
    if !body.is_object() {
        return Some(format!(
            "Invalid input: expected object, received {}",
            validation::kind(Some(body))
        ));
    }
    match body["model"].as_str() {
        None => return Some(wrong("model", "string")),
        Some("") => return Some("model is required".into()),
        _ => {}
    }
    match body["messages"].as_array() {
        None => return Some(wrong("messages", "array")),
        Some(v) if v.is_empty() => return Some("messages must be a non-empty array".into()),
        _ => {}
    }
    body.get("stream")
        .filter(|v| !v.is_boolean())
        .map(|_| wrong("stream", "boolean"))
}
