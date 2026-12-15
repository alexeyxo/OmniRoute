mod catalog;
mod chat;
mod detect;
mod engine;
mod render;
mod retention;
pub(crate) use chat::apply;
mod truncate;
pub(super) use engine::preview;
mod document;
mod rules;
mod samples;
mod structural;
mod suggestions;
mod validate;
pub(super) use validate::issues;

pub(super) use catalog::{filters, import};
pub(super) use samples::{discover, learn, raw};

static COLLATOR: LazyLock<icu_collator::CollatorBorrowed<'static>> = LazyLock::new(|| {
    icu_collator::Collator::try_new(Default::default(), Default::default()).expect("RTK collation")
});
static RTK: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/rtk.json")).expect("RTK catalog")
});
fn entries(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn digest(content: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(content.as_bytes()))
}

use super::*;
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use std::fmt;

fn schema() -> &'static Value {
    &CATALOG["schemas"]["settings"]["properties"]["rtkConfig"]
}

// SQLite may contain older values outside today's write bounds. Accept the
// known keys, clamp persisted numbers and discard non-string filter names.
pub(super) fn normalize(stored: &Value) -> Value {
    let mut out = CATALOG["defaults"]["rtkConfig"].clone();
    for (key, rule) in schema()["properties"].as_object().unwrap() {
        let Some(v) = stored.get(key) else { continue };
        if let Some(n) = v.as_f64()
            && rule["type"] == "integer"
        {
            let min = rule["minimum"].as_i64().unwrap();
            let max = rule["maximum"].as_i64().unwrap();
            out[key] = json!((n.floor() as i64).clamp(min, max));
        } else if let Some(a) = v.as_array()
            && rule["type"] == "array"
        {
            out[key] = json!(a.iter().filter_map(Value::as_str).collect::<Vec<_>>());
        } else if let Ok(value) = validation::field(rule, Some(v)) {
            out[key] = value;
        }
    }
    out
}

// Zod diagnostics and tied JSON table columns use Object.keys order.
// Keep the global serde_json::Value ordering unchanged for other APIs.
struct Keys(Vec<String>);
impl<'de> serde::Deserialize<'de> for Keys {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_map(ExtraKeys).map(Self)
    }
}
struct ExtraKeys;
impl<'de> Visitor<'de> for ExtraKeys {
    type Value = Vec<String>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }
    fn visit_map<M: MapAccess<'de>>(
        self,
        mut map: M,
    ) -> std::result::Result<Self::Value, M::Error> {
        let mut keys = vec![];
        let mut seen = HashSet::new();
        while let Some((k, _)) = map.next_entry::<String, IgnoredAny>()? {
            if seen.insert(k.clone()) {
                keys.push(k)
            }
        }
        keys.sort_by_key(|s| {
            s.parse::<u32>()
                .ok()
                .filter(|n| n.to_string() == *s)
                .unwrap_or(u32::MAX)
        });
        Ok(keys)
    }
}
pub(super) fn settings_input(body: &[u8], rtk_only: bool) -> std::result::Result<Value, Response> {
    let (rules, order) = if rtk_only {
        (schema(), &CATALOG["rtkFields"])
    } else {
        (&CATALOG["schemas"]["settings"], &CATALOG["settingsFields"])
    };
    let patch: Value = serde_json::from_slice(body)
        .map_err(|_| fail(StatusCode::BAD_REQUEST, "Invalid JSON body"))?;
    if let Err(message) = validation::field(rules, Some(&patch)) {
        return Err(validation::invalid(vec![
            json!({"field":"","message":message}),
        ]));
    }
    let mut issues = vec![];
    let props = &rules["properties"];
    for key in order.as_array().unwrap().iter().filter_map(Value::as_str) {
        let Some(v) = patch.get(key) else { continue };
        let rule = &props[key];
        // Unions are checked by parse below, not by the scalar diagnostics.
        if !rule["type"].is_string() {
            continue;
        }
        if let Err(message) = validation::field(rule, Some(v)) {
            issues.push(json!({"field":key,"message":message}));
        } else if rule["items"]["type"].is_string()
            && let Some(list) = v.as_array()
        {
            for (i, item) in list.iter().enumerate() {
                if let Err(message) = validation::field(&rule["items"], Some(item)) {
                    issues.push(json!({"field":format!("{key}.{i}"),"message":message}));
                }
            }
        }
    }
    if patch
        .as_object()
        .unwrap()
        .keys()
        .any(|k| props.get(k).is_none())
    {
        let mut keys = serde_json::Deserializer::from_slice(body)
            .deserialize_map(ExtraKeys)
            .map_err(|_| fail(StatusCode::BAD_REQUEST, "Invalid JSON body"))?;
        keys.retain(|k| props.get(k).is_none());
        let suffix = if keys.len() == 1 { "" } else { "s" };
        let list = keys
            .iter()
            .map(|k| json!(k).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        issues.push(
            json!({"field":"","keys":keys,"message":format!("Unrecognized key{suffix}: {list}")}),
        );
    }
    if !issues.is_empty() {
        return Err(validation::invalid(issues));
    }
    if rtk_only {
        return Ok(json!({"rtkConfig":patch}));
    }
    validation::parse(patch, rules)
        .map_err(|e| validation::invalid(vec![json!({"field":"body","message":e.to_string()})]))
}
pub(crate) fn inspect(dir: &std::path::Path, text: &str) -> Value {
    let settings = normalize(&Value::Null);
    engine::Engine::new(dir, &settings, false).process(text, None, structural::Input::Shell)
}
