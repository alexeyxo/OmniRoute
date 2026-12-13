use super::*;
use regex::{Captures, Regex};

pub(super) fn failed(text: &str) -> bool {
    static FAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bFAIL\b|✖|Error|Traceback").unwrap());
    static COUNTS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"(?i)([0-9]{1,9})\s{1,8}failed",
            r"(?i)failed[:\s]{1,8}([0-9]{1,9})",
        ]
        .map(|s| Regex::new(s).unwrap())
        .into()
    });
    FAIL.is_match(text)
        || COUNTS
            .iter()
            .find_map(|r| r.captures(text))
            .is_some_and(|c| !c[1].trim_matches('0').is_empty())
}
fn green(text: &str) -> Option<String> {
    static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    static SUMMARY: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"={3,}\s+\d+\s+passed",
            r"Tests:\s+\d+\s+passed",
            r"(?i)\d+\s+tests?\s+passed",
        ]
        .map(|s| Regex::new(s).unwrap())
        .into()
    });
    let text = ANSI.replace_all(text, "");
    if failed(&text) {
        return None;
    }
    if text.trim().is_empty() {
        return Some("ESLint: 0 problems found".into());
    }
    SUMMARY
        .iter()
        .find_map(|r| text.lines().find(|l| r.is_match(l)))
        .map(|s| s.trim().to_owned())
}
fn plan(text: &str) -> Option<String> {
    static PLAN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"Plan:\s+(\d+)\s+to add,\s+(\d+)\s+to change,\s+(\d+)\s+to destroy").unwrap()
    });
    static RESOURCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^#\s+(\S+)\s+will\s+be\s+(.+)$").unwrap());
    if text.lines().any(|l| l.starts_with("No changes.")) {
        return None;
    }
    let c = PLAN.captures(text)?;
    let mut out = format!("Plan: +{} ~{} -{}", &c[1], &c[2], &c[3]);
    for c in text.lines().filter_map(|l| RESOURCE.captures(l.trim())) {
        out.push_str(&format!("\n  # {} will be {}", &c[1], &c[2]));
    }
    Some(out)
}
fn cell(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a.iter().map(cell).collect::<Vec<_>>().join(","),
        _ => v.to_string(),
    }
}
fn table(text: &str) -> Option<String> {
    use std::collections::HashMap;
    let (raw, data) = serde_json::from_str::<Value>(text)
        .ok()
        .map(|v| (text, v))
        .or_else(|| {
            let part = text.get(text.find('[')?..=text.rfind(']')?)?;
            serde_json::from_str(part).ok().map(|v| (part, v))
        })?;
    let rows = data.as_array()?;
    if rows.len() < 2 {
        return None;
    }
    let mut counts = HashMap::new();
    let mut columns = vec![];
    let order: Vec<Keys> = serde_json::from_str(raw).ok()?;
    for (row, keys) in rows.iter().zip(&order) {
        for k in &keys.0 {
            let v = &row[k];
            if v.is_object() || v.is_array() {
                continue;
            }
            let count = counts.entry(k.as_str()).or_insert(0);
            if *count == 0 {
                columns.push(k.as_str())
            }
            *count += 1;
        }
    }
    columns.retain(|k| counts[k] >= rows.len() / 2);
    if columns.is_empty() {
        return None;
    }
    let priority = ["name", "id", "status", "type", "kind"];
    columns.sort_by_key(|k| {
        (
            priority.iter().position(|p| p == k).unwrap_or(5),
            std::cmp::Reverse(counts[k]),
        )
    });
    columns.truncate(5);
    let mut out = columns.join("\t");
    for row in rows.iter().take(200) {
        out.push('\n');
        out.push_str(
            &columns
                .iter()
                .map(|k| cell(&row[*k]))
                .collect::<Vec<_>>()
                .join("\t"),
        );
    }
    if rows.len() > 200 {
        out.push_str(&format!("\n… (+{} more)", rows.len() - 200))
    }
    Some(out)
}
pub(super) fn apply(text: &str, kind: &str) -> Option<(&'static str, String)> {
    Some(match kind {
        "git-diff" if text.contains("@@ ") => {
            let out = text
                .split('\n')
                .filter(|l| {
                    l.starts_with("diff --git ")
                        || l.starts_with("@@ ")
                        || l.strip_prefix(['+', '-'])
                            .is_some_and(|s| !s.starts_with(['+', '-']))
                })
                .collect::<Vec<_>>()
                .join("\n");
            if out == text {
                return None;
            }
            ("rtk-render:git-diff", out)
        }
        "test-pytest" | "test-jest" | "test-vitest" | "build-eslint" => {
            ("rtk-render:test-green", green(text)?)
        }
        "terraform-plan" | "tofu-plan" => ("rtk-render:terraform-plan", plan(text)?),
        "aws" | "json-output" => ("rtk-render:structured-table", table(text)?),
        _ => return None,
    })
}

fn language(hint: &str, code: &str) -> &'static str {
    match hint.to_ascii_lowercase().as_str() {
        "js" | "jsx" | "javascript" => "javascript",
        "ts" | "tsx" | "typescript" => "typescript",
        "py" | "python" => "python",
        "rs" | "rust" => "rust",
        "go" => "go",
        "rb" | "ruby" => "ruby",
        "java" => "java",
        _ => {
            static TYPES: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
                [
                    (
                        "typescript",
                        r"\b(?:interface|type)\s+\w+\s*=|:\s*(?:string|number|boolean)\b",
                    ),
                    ("javascript", r"\b(?:const|let|function|import|export)\b|=>"),
                    ("python", r"\bdef\s+\w+\(|\bimport\s+\w+|print\("),
                    ("rust", r"\bfn\s+\w+\(|\blet\s+mut\b|println!\("),
                    ("go", r"\bfunc\s+\w+\(|package\s+\w+"),
                    ("java", r"\bclass\s+\w+|System\.out\.println"),
                    ("ruby", r"\bdef\s+\w+|puts\s+|end\s*$"),
                ]
                .into_iter()
                .map(|(k, p)| (k, Regex::new(p).unwrap()))
                .collect()
            });
            TYPES
                .iter()
                .find(|(_, r)| r.is_match(code))
                .map_or("unknown", |v| v.0)
        }
    }
}
fn strip_comments(text: &str, docs: bool) -> Option<String> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())
        .ok()?;
    let tree = parser.parse(text, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut cursor = tree.walk();
    let mut out = String::new();
    let mut last = 0;
    loop {
        let node = cursor.node();
        if node.kind().starts_with("jsx_") {
            return None;
        }
        if node.kind() == "comment" && !(docs && text[node.start_byte()..].starts_with("/**")) {
            out.push_str(&text[last..node.start_byte()]);
            last = node.end_byte();
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                out.push_str(&text[last..]);
                return Some(out);
            }
        }
    }
}
pub(super) fn code(text: &str, config: &Value) -> Option<String> {
    static FENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)```([A-Za-z0-9_+.-]*)\r?\n(.*?)```").unwrap());
    let mut changed = false;
    let output = FENCE.replace_all(text, |c: &Captures| {
        let raw = &c[2];
        let hint = &c[1];
        let lang = language(hint, raw);
        let stripped =
            if config["stripCodeComments"] == true && matches!(lang, "javascript" | "typescript") {
                strip_comments(raw, config["preserveDocstrings"] != false)
            } else {
                None
            };
        let result = stripped
            .as_deref()
            .unwrap_or(raw)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|l| l.trim_end_matches([' ', '\t']))
            .collect::<Vec<_>>()
            .join("\n");
        if !result.is_empty()
            && raw.split('\n').count() == result.split('\n').count()
            && result == raw.trim()
        {
            return c[0].to_string();
        }
        changed = true;
        let name = if hint.is_empty() { lang } else { hint };
        format!("```{name}\n{result}\n```")
    });
    changed.then(|| output.into_owned())
}
