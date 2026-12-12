use super::*;
use serde::Serialize;

pub(super) const ENDPOINTS: &[&str] = &[
    "/v1/responses",
    "/v1/chat/completions",
    "/v1/embeddings",
    "/v1/completions",
    "/v1/moderations",
    "/v1/images/generations",
    "/v1/videos/generations",
];

// A serialized Zod issue array is the public error.message on this endpoint.
#[derive(Serialize)]
#[serde(untagged)]
enum Problem<'a> {
    Type {
        expected: &'a str,
        code: &'a str,
    },
    Choice {
        code: &'a str,
        values: &'a [&'a str],
    },
    Min {
        origin: &'a str,
        code: &'a str,
        minimum: usize,
        inclusive: bool,
    },
    Max {
        origin: &'a str,
        code: &'a str,
        maximum: usize,
        inclusive: bool,
    },
    Custom {
        code: &'a str,
    },
    Key {
        code: &'a str,
        origin: &'a str,
        issues: Vec<Issue<'a>>,
    },
}
#[derive(Serialize)]
struct Issue<'a> {
    #[serde(flatten)]
    problem: Problem<'a>,
    path: Vec<&'a str>,
    message: String,
}
fn wrong<'a>(path: Vec<&'a str>, expected: &'static str, v: Option<&Value>) -> Issue<'a> {
    let name = match v {
        Some(Value::String(_)) => "string",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Null) => "null",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
        None => "undefined",
    };
    Issue {
        problem: Problem::Type {
            expected,
            code: "invalid_type",
        },
        path,
        message: format!("Invalid input: expected {expected}, received {name}"),
    }
}
fn large<'a>(path: Vec<&'a str>, maximum: usize) -> Issue<'a> {
    Issue {
        problem: Problem::Max {
            origin: "string",
            code: "too_big",
            maximum,
            inclusive: true,
        },
        path,
        message: format!("Too big: expected string to have <={maximum} characters"),
    }
}
fn choice<'a>(
    issues: &mut Vec<Issue<'a>>,
    path: Vec<&'a str>,
    v: &Value,
    values: &'static [&'static str],
) {
    if v.as_str().is_some_and(|s| values.contains(&s)) {
        return;
    }
    let message = if values.len() == 1 {
        format!("Invalid input: expected \"{}\"", values[0])
    } else {
        format!(
            "Invalid option: expected one of \"{}\"",
            values.join("\"|\"")
        )
    };
    issues.push(Issue {
        problem: Problem::Choice {
            code: "invalid_value",
            values,
        },
        path,
        message,
    });
}
pub(super) fn batch(v: &Value) -> Result<(), String> {
    let mut issues = Vec::new();
    if !v.is_object() {
        issues.push(wrong(vec![], "object", Some(v)));
    } else {
        match v["input_file_id"].as_str() {
            None => issues.push(wrong(
                vec!["input_file_id"],
                "string",
                v.get("input_file_id"),
            )),
            Some("") => issues.push(Issue {
                problem: Problem::Min {
                    origin: "string",
                    code: "too_small",
                    minimum: 1,
                    inclusive: true,
                },
                path: vec!["input_file_id"],
                message: "Too small: expected string to have >=1 characters".into(),
            }),
            _ => {}
        }
        choice(&mut issues, vec!["endpoint"], &v["endpoint"], ENDPOINTS);
        choice(
            &mut issues,
            vec!["completion_window"],
            &v["completion_window"],
            &["24h"],
        );
        if let Some(m) = v.get("metadata") {
            if let Some(map) = m.as_object() {
                for (k, value) in map {
                    let path = vec!["metadata", k];
                    if k.encode_utf16().count() > 64 {
                        issues.push(Issue {
                            problem: Problem::Key {
                                code: "invalid_key",
                                origin: "record",
                                issues: vec![large(vec![], 64)],
                            },
                            path,
                            message: "Invalid key in record".into(),
                        });
                    } else if let Some(s) = value.as_str() {
                        if s.encode_utf16().count() > 512 {
                            issues.push(large(path, 512));
                        }
                    } else {
                        issues.push(wrong(path, "string", Some(value)));
                    }
                }
                if map.len() > 16 {
                    issues.push(Issue {
                        problem: Problem::Custom { code: "custom" },
                        path: vec!["metadata"],
                        message: "metadata may have at most 16 keys".into(),
                    });
                }
            } else {
                issues.push(wrong(vec!["metadata"], "record", Some(m)));
            }
        }
        if let Some(ttl) = v.get("output_expires_after") {
            if ttl.is_object() {
                choice(
                    &mut issues,
                    vec!["output_expires_after", "anchor"],
                    &ttl["anchor"],
                    &["created_at"],
                );
                let path = vec!["output_expires_after", "seconds"];
                match ttl["seconds"].as_f64() {
                    None => issues.push(wrong(path, "number", ttl.get("seconds"))),
                    Some(n) if n.fract() != 0.0 => {
                        issues.push(wrong(path, "int", ttl.get("seconds")))
                    }
                    Some(n) if n < 3600.0 => issues.push(Issue {
                        problem: Problem::Min {
                            origin: "number",
                            code: "too_small",
                            minimum: 3600,
                            inclusive: true,
                        },
                        path,
                        message: "Too small: expected number to be >=3600".into(),
                    }),
                    Some(n) if n > 2592000.0 => issues.push(Issue {
                        problem: Problem::Max {
                            origin: "number",
                            code: "too_big",
                            maximum: 2592000,
                            inclusive: true,
                        },
                        path,
                        message: "Too big: expected number to be <=2592000".into(),
                    }),
                    _ => {}
                }
            } else {
                issues.push(wrong(vec!["output_expires_after"], "object", Some(ttl)));
            }
        }
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(serde_json::to_string_pretty(&issues).expect("serializable validation issues"))
    }
}
