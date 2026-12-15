use super::*;

#[derive(Default)]
struct Issues(Vec<Value>);
impl Issues {
    fn add(&mut self, field: &str, message: impl AsRef<str>) {
        self.0
            .push(json!({"field":field,"message":message.as_ref()}));
    }
    fn wrong(&mut self, field: &str, expected: &str, value: Option<&Value>) {
        let kind = match value {
            None => "undefined",
            Some(Value::Null) => "null",
            Some(Value::Array(_)) => "array",
            Some(Value::Object(_)) => "object",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::String(_)) => "string",
            Some(Value::Number(_)) => "number",
        };
        self.add(
            field,
            format!("Invalid input: expected {expected}, received {kind}"),
        );
    }
    fn extra(&mut self, field: &str, object: &Value, allowed: &[&str]) {
        let Some(map) = object.as_object() else {
            return;
        };
        let keys: Vec<_> = map
            .keys()
            .filter(|key| !allowed.contains(&key.as_str()))
            .collect();
        if !keys.is_empty() {
            let suffix = if keys.len() > 1 { "s" } else { "" };
            let list = keys
                .iter()
                .map(|key| format!("{key:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            self.0.push(json!({"field":field,"keys":keys,"message":format!("Unrecognized key{suffix}: {list}")}));
        }
    }
    fn array<'a>(&mut self, field: &str, value: Option<&'a mut Value>) -> &'a mut [Value] {
        match value {
            Some(Value::Array(items)) => {
                if items.is_empty() {
                    self.add(field, "Too small: expected array to have >=1 items");
                }
                items
            }
            other => {
                self.wrong(field, "array", other.as_deref());
                &mut []
            }
        }
    }
    fn text(&mut self, field: &str, value: Option<&mut Value>, path: bool) {
        if let Some(Value::String(s)) = value {
            *s = s.trim().to_owned();
            if s.is_empty() {
                self.add(field, "Too small: expected string to have >=1 characters");
            }
            if path && !safe(s) {
                self.add(
                    field,
                    "path must not contain __proto__, constructor or prototype segments",
                );
            }
        } else {
            self.wrong(field, "string", value.as_deref());
        }
    }
    fn condition(&mut self, field: &str, c: &mut Value) {
        if !c.is_object() {
            return self.wrong(field, "object", Some(c));
        }
        let path = format!("{field}.path");
        self.text(&path, c.get_mut("path"), true);
        if c["path"]
            .as_str()
            .is_some_and(|s| segments(s).next().is_none())
        {
            self.add(&path, "path needs at least one nonempty segment");
        }
        let ops = ["eq", "neq", "in", "exists", "missing"];
        let op = c["op"].as_str().unwrap_or_default();
        if !ops.contains(&op) {
            self.0
                .push(validation::choice(&format!("{field}.op"), &ops));
        }
        self.extra(field, c, &["op", "path", "value"]);
        if !ops.contains(&op) || !c["path"].is_string() {
            return;
        }
        let needs = matches!(op, "eq" | "neq" | "in");
        let at = format!("{field}.value");
        if needs != c.get("value").is_some() {
            self.add(
                &at,
                format!(
                    "op {op:?} {}",
                    if needs {
                        "needs a value"
                    } else {
                        "takes no value"
                    }
                ),
            );
        } else if op == "in" && !c["value"].is_array() {
            self.add(&at, "op \"in\" needs a list");
        }
    }
    fn rule(&mut self, field: &str, rule: &mut Value, filter: bool) {
        if !rule.is_object() {
            return self.wrong(field, "object", Some(rule));
        }
        let models = format!("{field}.models");
        for (i, spec) in self
            .array(&models, rule.get_mut("models"))
            .iter_mut()
            .enumerate()
        {
            let prefix = format!("{models}.{i}");
            if !spec.is_object() {
                self.wrong(&prefix, "object", Some(spec));
                continue;
            }
            self.text(&format!("{prefix}.name"), spec.get_mut("name"), false);
            if let Some(protocol) = spec.get_mut("protocol") {
                self.text(&format!("{prefix}.protocol"), Some(protocol), false);
            }
            self.extra(&prefix, spec, &["name", "protocol"]);
        }
        let params = format!("{field}.params");
        if filter {
            for (i, path) in self
                .array(&params, rule.get_mut("params"))
                .iter_mut()
                .enumerate()
            {
                self.text(&format!("{params}.{i}"), Some(path), true);
            }
        } else if let Some(Value::Object(map)) = rule.get_mut("params") {
            if map.is_empty() {
                self.add(&params, "params must contain at least one path");
            }
            for (key, value) in std::mem::take(map) {
                if key.trim().is_empty() || !safe(&key) {
                    self.add(&format!("{params}.{key}"), "Invalid key in record");
                }
                map.insert(key.trim().to_owned(), value);
            }
        } else {
            self.wrong(&params, "record", rule.get("params"));
        }
        if let Some(when) = rule.get_mut("when") {
            let prefix = format!("{field}.when");
            for (i, c) in self.array(&prefix, Some(when)).iter_mut().enumerate() {
                self.condition(&format!("{prefix}.{i}"), c);
            }
        }
        self.extra(field, rule, &["models", "params", "when"]);
    }
}
pub(super) fn parse(mut raw: Value) -> Result<Value, Vec<Value>> {
    let mut errors = Issues::default();
    let fields = ["default", "override", "filter", "defaultRaw", "default-raw"];
    let mut config = empty();
    if raw.is_object() {
        for key in fields {
            let Some(items) = raw.get_mut(key) else {
                continue;
            };
            let Some(rules) = items.as_array_mut() else {
                errors.wrong(key, "array", Some(items));
                continue;
            };
            for (i, rule) in rules.iter_mut().enumerate() {
                errors.rule(&format!("{key}.{i}"), rule, key == "filter");
            }
            let dest = if key == "default-raw" {
                "defaultRaw"
            } else {
                key
            };
            config[dest].as_array_mut().unwrap().append(rules);
        }
        errors.extra("", &raw, &fields);
        if fields.iter().all(|key| raw.get(*key).is_none()) {
            errors.add("", "No valid fields to update");
        }
    } else {
        errors.wrong("", "object", Some(&raw));
    }
    if errors.0.is_empty() {
        Ok(config)
    } else {
        Err(errors.0)
    }
}
