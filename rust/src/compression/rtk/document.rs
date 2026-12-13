use super::*;
use toml_edit::{DocumentMut, Item, TableLike, Value as Toml};

pub(super) const MAX_BYTES: usize = 1024 * 1024;

fn category(id: &str, command: &str) -> &'static str {
    static CATEGORIES: LazyLock<Vec<(&str, regex::Regex)>> = LazyLock::new(|| {
        [
            ("git", "git|gh"),
            (
                "test",
                "test|jest|vitest|pytest|cargo test|go test|rspec|playwright",
            ),
            (
                "build",
                "build|tsc|eslint|ruff|clippy|gradle|make|next|vite|webpack",
            ),
            ("docker", "docker|kubectl|podman|compose"),
            ("package", "npm|pnpm|yarn|bun|pip|poetry|uv|bundle|composer"),
            ("infra", "terraform|tofu|ansible|helm|pulumi"),
            ("cloud", "aws|gcloud|az|cloudflare"),
            ("shell", "ls|find|grep|rg|df|du|ps|systemctl|ssh|rsync"),
        ]
        .into_iter()
        .map(|(name, words)| {
            (
                name,
                regex::Regex::new(&format!(r"(?-u)\b(?:{words})\b")).unwrap(),
            )
        })
        .collect()
    });
    let value = format!("{id} {command}").to_lowercase();
    CATEGORIES
        .iter()
        .find(|(_, re)| re.is_match(&value))
        .map_or("generic", |(name, _)| *name)
}

fn scalar(value: &Toml) -> Value {
    match value {
        Toml::Array(a) => Value::Array(a.iter().map(scalar).collect()),
        Toml::InlineTable(t) => table(t),
        Toml::String(s) => json!(s.value()),
        Toml::Integer(n) => json!(n.value()),
        Toml::Float(n) => json!(n.value()),
        Toml::Boolean(b) => json!(b.value()),
        Toml::Datetime(_) => Value::Null,
    }
}
fn table(t: &dyn TableLike) -> Value {
    Value::Object(
        t.iter()
            .map(|(key, item)| {
                let value = match item {
                    Item::Table(map) => table(map),
                    Item::ArrayOfTables(list) => {
                        Value::Array(list.iter().map(|t| table(t)).collect())
                    }
                    Item::Value(v) => scalar(v),
                    Item::None => Value::Null,
                };
                (key.to_string(), value)
            })
            .collect(),
    )
}
fn order<'a>(doc: &'a DocumentMut, key: &str) -> Vec<&'a str> {
    let Some(t) = doc.get(key).and_then(Item::as_table_like) else {
        return vec![];
    };
    let mut names: Vec<_> = t.iter().map(|(name, _)| name).collect();
    // Object.keys enumerates canonical array indices before other names.
    names.sort_by_key(|name| {
        name.parse::<u32>()
            .ok()
            .filter(|n| n.to_string() == *name)
            .unwrap_or(u32::MAX)
    });
    names
}
// smol-toml anchors unfinished keys, strings and invalid array values at
// the start of the token. toml_edit can instead point at end of input.
fn syntax_prefix(content: &str, offset: usize) -> &str {
    let prefix = &content[..content.floor_char_boundary(offset)];
    if offset != content.len() {
        return prefix;
    }
    let line = prefix.rsplit('\n').next().unwrap_or_default();
    let trimmed = line.trim_start();
    if !trimmed.contains('=') && !trimmed.ends_with(']') {
        let header = trimmed.trim_start_matches('[').trim_start();
        return &prefix[..prefix.len() - header.len()];
    }
    if let Some((_, rhs)) = line.split_once('=') {
        let value = rhs.trim_start();
        if value.starts_with(['"', '\'']) && !value[1..].contains(&value[..1]) {
            return &prefix[..prefix.len() - value.len()];
        }
        if let Some((_, last)) = value.rsplit_once('[') {
            let token = last.rsplit(',').next().unwrap_or_default().trim_start();
            if token.is_empty() {
                return &prefix[..prefix.len() - last.len() - 1];
            }
            if token.chars().all(char::is_alphabetic)
                && !matches!(token, "true" | "false" | "nan" | "inf")
            {
                return &prefix[..prefix.len() - token.len()];
            }
        }
    }
    prefix
}

pub(super) fn parse(content: &str) -> Result<(Value, Value), String> {
    if content.len() > MAX_BYTES {
        return Err(format!("file exceeds the {MAX_BYTES}-byte limit"));
    }
    let doc = content.parse::<DocumentMut>().map_err(|e| {
        let Some(span) = e.span() else {
            return "invalid TOML syntax".to_string();
        };
        let prefix = syntax_prefix(content, span.start);
        let line = prefix.bytes().filter(|c| *c == b'\n').count() + 1;
        let column = prefix
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .encode_utf16()
            .count()
            + 1;
        format!("invalid TOML syntax (line {line}, column {column})")
    })?;
    let data = table(doc.as_table());
    validate::toml(&data)?;
    let names = order(&doc, "filters");
    if names.is_empty() {
        return Err("document contains no filters".into());
    }
    for name in order(&doc, "tests") {
        if data["filters"].get(name).is_none() {
            return Err(format!("tests reference unknown filter '{name}'"));
        }
    }
    let mut filters = vec![];
    let mut outcomes = vec![];
    let mut untested = vec![];
    let mut warnings = vec![];
    let mut stderr = vec![];
    let mut passed = true;
    let mut budget = 32 * MAX_BYTES;
    for name in names {
        let filter = &data["filters"][name];
        let command = string(&filter["match_command"]);
        let tests = entries(&data["tests"][name]);
        let rules = rules::Rules::parse(name, filter)?;
        for test in tests {
            let actual = rules.run(string(&test["input"]), &mut budget)?;
            let actual = actual.trim_end_matches('\n');
            let expected = string(&test["expected"]).trim_end_matches('\n');
            passed &= actual == expected;
            budget = budget
                .checked_sub(name.len())
                .ok_or("RTK inline test exceeds the processing limit")?;
            outcomes.push(json!({
                "filterId":name,"testName":test["name"],"passed":actual==expected,
                "actual":actual,"expected":expected
            }));
        }
        filters.push(json!({
            "id":name,"description":string(&filter["description"]),
            "category":category(name,command),"commandPatterns":[command],"testCount":tests.len()
        }));
        if tests.is_empty() {
            untested.push(name);
            warnings.push(format!(
                "Filter '{name}' has no inline tests and should be reviewed before installation"
            ));
        }
        if filter["filter_stderr"] == true {
            stderr.push(format!("Filter '{name}': filter_stderr is accepted as a no-op because OmniRoute receives already-captured tool output"));
        }
    }
    warnings.extend(stderr);
    Ok((
        json!({"schemaVersion":1,"sha256":digest(content),"passed":passed,
        "filters":filters,"outcomes":outcomes,"filtersWithoutTests":untested,"warnings":warnings}),
        data,
    ))
}
