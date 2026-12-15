use super::*;
use detect::{Detection, detect};
use regex::{Regex, RegexBuilder};
use std::path::Path as Dir;

pub(super) fn tokens(text: &str) -> usize {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)data:image/[a-z0-9.+-]+;base64,[A-Za-z0-9+/=]+").unwrap()
    });
    IMAGE
        .replace_all(text, "")
        .encode_utf16()
        .count()
        .div_ceil(4)
}
pub(super) fn int(v: &Value) -> usize {
    v.as_f64().unwrap_or_default() as usize
}
pub(super) fn max_lines(config: &Value, n: usize) -> usize {
    match string(&config["intensity"]) {
        "minimal" => (n.saturating_mul(3)).div_ceil(2),
        "aggressive" => n.div_ceil(2),
        _ => n,
    }
    .max(1)
}

pub(super) fn collapse(text: &str, threshold: usize, group: bool) -> Option<String> {
    let text = text.replace("\r\n", "\n");
    let mut lines = text.split('\n').peekable();
    let mut out = String::new();
    let mut changed = false;
    let mut first = true;
    while let Some(line) = lines.next() {
        let norm = group.then(|| suggestions::normalize_for(line.trim(), false));
        let mut run = vec![line];
        while let Some(next) = lines.next_if(|next| match &norm {
            Some(key) => suggestions::normalize_for(next.trim(), false) == *key,
            None => *next == line,
        }) {
            run.push(next)
        }
        if !first {
            out.push('\n')
        }
        first = false;
        let n = run.len();
        if n >= threshold.max(2) && (group || !line.trim().is_empty()) {
            changed = true;
            if group {
                out.push_str(&format!("{line} [rtk:grouped ×{n}]"))
            } else {
                out.push_str(&format!(
                    "{line}\n[line repeated {}x]\n[rtk:dropped {} repeated lines]",
                    n - 1,
                    n - 1
                ))
            }
        } else {
            out.push_str(&run.join("\n"))
        }
    }
    changed.then_some(out)
}

fn pattern(s: &str, multi: bool) -> Option<Regex> {
    RegexBuilder::new(&s.replace(r"\/", "/").replace(r"\b", r"(?-u:\b)"))
        .case_insensitive(true)
        .multi_line(multi)
        .size_limit(1 << 20)
        .build()
        .ok()
}
fn matcher(s: &str) -> Option<fancy_regex::Regex> {
    if rules::UNSAFE.is_match(s) {
        return None;
    }
    fancy_regex::RegexBuilder::new(s)
        .case_insensitive(true)
        .multi_line(true)
        .backtrack_limit(100_000)
        .delegate_size_limit(1 << 20)
        .build()
        .ok()
}
struct Filter {
    id: String,
    source: String,
    toml: bool,
    types: Vec<String>,
    command: Vec<fancy_regex::Regex>,
    content: Vec<fancy_regex::Regex>,
    priority: Vec<Regex>,
    definition: Value,
}
impl Filter {
    fn from(f: &Value) -> Self {
        let raw = f.get("definition").unwrap_or(f);
        let toml = f["sourceFormat"] == "rtk-toml-v1";
        let mut item = Self {
            id: string(&f["id"]).to_owned(),
            source: string(&f["source"]).to_owned(),
            toml,
            types: entries(&f["commandTypes"])
                .iter()
                .map(|v| string(v).to_owned())
                .collect(),
            command: vec![],
            content: vec![],
            priority: vec![],
            definition: Value::Null,
        };
        if toml {
            item.command = matcher(string(&raw["match_command"])).into_iter().collect();
            item.definition = raw.clone();
            return item;
        }
        let canonical = raw.get("label").is_some();
        let r = if canonical { &raw["rules"] } else { raw };
        let field = |k: &str, legacy: &str| &r[if canonical { k } else { legacy }];
        let compile = |v: &Value| {
            entries(v)
                .iter()
                .filter_map(|s| matcher(string(s)))
                .collect::<Vec<_>>()
        };
        item.command = compile(if canonical {
            &raw["match"]["commands"]
        } else {
            &raw["commandPatterns"]
        });
        item.content = compile(if canonical {
            &raw["match"]["patterns"]
        } else {
            &raw["matchPatterns"]
        });
        let priority = if canonical {
            vec![
                &raw["preserve"]["errorPatterns"],
                &raw["preserve"]["summaryPatterns"],
                &RTK["priorities"],
            ]
        } else {
            vec![&r["priorityPatterns"]]
        };
        item.priority = priority
            .into_iter()
            .flat_map(entries)
            .filter_map(|p| pattern(string(p), false))
            .collect();
        let dedup = r
            .get("deduplicate")
            .and_then(Value::as_bool)
            .unwrap_or(!canonical && !entries(&r["collapsePatterns"]).is_empty());
        item.definition = json!({
            "json":true,"strip_ansi":r["stripAnsi"],"stderr":r["filterStderr"],"replace":r["replace"],
            "match_output":r["matchOutput"],"strip_lines_matching":field("dropPatterns","stripPatterns"),
            "keep_lines_matching":field("includePatterns","keepPatterns"),"collapse":r["collapsePatterns"],
            "deduplicate":dedup,"truncate_lines_at":r["truncateLineAt"],"max_lines":r["maxLines"],
            "head_lines":field("headLines","preserveHead"),"tail_lines":field("tailLines","preserveTail"),
            "on_empty":r["onEmpty"]
        });
        item
    }
    fn matches(&self, d: &Detection) -> bool {
        d.command.is_some_and(|cmd| {
            self.command
                .iter()
                .any(|p| p.is_match(cmd).unwrap_or(false))
        })
    }
    fn run(
        &self,
        config: &Value,
        d: &Detection,
        text: &str,
    ) -> Result<(String, Vec<String>), String> {
        let mut def = self.definition.clone();
        if !self.toml {
            let max = int(&def["max_lines"]);
            def["max_lines"] = json!(max_lines(
                config,
                if max > 0 {
                    max
                } else {
                    int(&config["maxLinesPerResult"])
                }
            ));
        }
        if d.confidence < 0.5 && !self.matches(d) {
            for k in ["strip_lines_matching", "keep_lines_matching", "collapse"] {
                def[k] = Value::Null
            }
        }
        let mut actions = vec![];
        let mut budget = 32 * document::MAX_BYTES;
        let text = rules::Rules::parse(&self.id, &def)?.apply(
            text,
            &mut budget,
            &mut actions,
            &self.priority,
        )?;
        Ok((
            text,
            actions.iter().map(|a| format!("{}:{a}", self.id)).collect(),
        ))
    }
}
static BUILTIN: LazyLock<Vec<Filter>> = LazyLock::new(|| {
    entries(&RTK["definitions"])
        .iter()
        .map(Filter::from)
        .collect()
});
static PRIORITY: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        pattern(string(&RTK["severity"]), false).unwrap(),
        pattern(r"^\s*\[(?:rtk|dedup|ccr|compressed)[:\]]", false).unwrap(),
    ]
});

pub(super) struct Engine<'a> {
    pub(super) config: &'a Value,
    dir: &'a Dir,
    custom: Vec<Filter>,
    structural: bool,
}
impl<'a> Engine<'a> {
    pub fn new(dir: &'a Dir, config: &'a Value, structural: bool) -> Self {
        let custom = catalog::custom(dir, config)
            .iter()
            .map(Filter::from)
            .collect();
        Self {
            config,
            custom,
            structural,
            dir,
        }
    }
    fn select(&self, text: &str, d: &Detection) -> Option<&Filter> {
        let mut fallback = None;
        for (source, list) in [
            ("project", &self.custom),
            ("global", &self.custom),
            ("builtin", &*BUILTIN),
        ] {
            let scope = list.iter().filter(|f| f.source == source);
            let selected = scope
                .clone()
                .find(|f| f.toml && f.matches(d))
                .or_else(|| scope.clone().find(|f| f.types.iter().any(|s| s == d.kind)))
                .or_else(|| scope.clone().find(|f| f.matches(d)))
                .or_else(|| {
                    scope
                        .clone()
                        .find(|f| f.content.iter().any(|p| p.is_match(text).unwrap_or(false)))
                });
            if selected.is_some() {
                return selected;
            }
            fallback = fallback.or_else(|| {
                scope
                    .clone()
                    .find(|f| f.types.iter().any(|s| s == "generic-output"))
            });
        }
        fallback
    }
    fn legacy(&self, text: &str, d: &Detection, skip: bool) -> (String, Vec<String>, Vec<String>) {
        let config = self.config;
        let mut result = text.to_string();
        let mut techniques = vec![];
        let mut applied = vec![];
        let doc = if d.kind == "unknown" {
            d.command.is_none()
                && !["Error:", "Exception:", "Traceback (most recent call last):"]
                    .iter()
                    .any(|s| text.contains(s))
        } else {
            skip && d.confidence < 0.5
        };
        let mut priority = PRIORITY.clone();
        let enabled = entries(&config["enabledFilters"]);
        if !skip
            && !doc
            && let Some(filter) = self.select(text, d)
            && !entries(&config["disabledFilters"])
                .iter()
                .any(|s| s == &filter.id)
            && (enabled.is_empty() || enabled.iter().any(|s| s == &filter.id))
            && let Ok((output, actions)) = filter.run(config, d, text)
        {
            result = output;
            if !actions.is_empty() {
                techniques.push("rtk-filter".into());
                applied = actions;
            }
            priority.extend_from_slice(&filter.priority);
        }
        if config["enableRenderers"] == true
            && let Some((name, out)) = render::apply(&result, d.kind)
        {
            result = out;
            techniques.push(name.into());
            applied.push(name.replacen("rtk-render", "rtk:render", 1));
        }
        if config["applyToCodeBlocks"] == true
            && let Some(out) = render::code(&result, config)
        {
            result = out;
            techniques.push("rtk-code-strip".into());
            applied.push("rtk:code-strip".into());
        }
        if !skip && let Some(out) = collapse(&result, int(&config["deduplicateThreshold"]), false) {
            result = out;
            techniques.push("rtk-dedup".into());
            applied.push("rtk:dedup".into());
        }
        if config["enableGrouping"] == true
            && let Some(out) = collapse(&result, int(&config["groupingThreshold"]), true)
        {
            result = out;
            techniques.push("rtk-grouping".into());
            applied.push("rtk:grouping".into());
        }
        let keep = if config["intensity"] == "aggressive" {
            16
        } else {
            24
        };
        let cap = truncate::Limits {
            lines: max_lines(config, int(&config["maxLinesPerResult"])),
            chars: int(&config["maxCharsPerResult"]),
            head: keep,
            tail: keep,
        };
        if !doc && let Some(out) = cap.apply(&result, &priority) {
            result = out;
            techniques.push("rtk-truncate".into());
            applied.push("rtk:truncate".into());
        }
        (result, techniques, applied)
    }
    pub fn process(&self, text: &str, command: Option<&str>, input: structural::Input) -> Value {
        use structural::Decision;
        let config = self.config;
        let d = detect(text, command);
        let decision = if self.structural {
            structural::decide(text, command, input, config, || {
                self.select(text, &d).is_some_and(|f| {
                    f.source != "builtin"
                        || !entries(&config["enabledFilters"]).is_empty()
                        || entries(&config["disabledFilters"])
                            .iter()
                            .any(|v| v == &f.id)
                })
            })
        } else {
            Decision::Legacy
        };
        let (result, mut techniques, mut applied) = match decision {
            Decision::Legacy | Decision::OverBudget => {
                let skip = matches!(input, structural::Input::Native(_));
                let (out, tech, mut rules) = self.legacy(text, &d, skip);
                if matches!(decision, Decision::OverBudget) {
                    rules.insert(0, "rtk:structural:over-budget".into());
                }
                (out, tech, rules)
            }
            Decision::Preserve => (text.to_owned(), vec![], vec![]),
            Decision::Rendered(name, out) => (
                out,
                vec![format!("rtk-render:{name}")],
                vec![format!("rtk:render:{name}")],
            ),
        };
        let before = tokens(text);
        let after = tokens(&result);
        let ptr = if after < before && config["rawOutputRetention"] != "never" {
            retention::store(self.dir, config, text, d.command)
        } else {
            None
        };
        if ptr.is_some() {
            techniques.push("rtk-raw-output-retention".into());
            applied.push("rtk:raw-output-retention".into())
        }
        let mut response = json!({"detection":d,"text":result,"compressed":after<before,"originalTokens":before,"compressedTokens":after,"techniquesUsed":techniques,"rulesApplied":applied});
        if let Some(pointer) = ptr {
            response["rawOutputPointers"] = json!([pointer]);
        }
        response
    }
}

pub(in crate::compression) async fn preview(State(app): State<App>, body: Bytes) -> Response {
    let Some(server) = &app.server else {
        return unsupported();
    };
    let Ok(input) = serde_json::from_slice::<Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Invalid JSON body"})),
        )
            .into_response();
    };
    let issues = validate::preview(&input, &body);
    if !issues.is_empty() {
        return validation::invalid(issues);
    }
    let data = server.data.clone();
    let config = normalize(&input["config"]);
    let flag = if structural::may_run(&config) {
        app.store
            .run(|db| crate::flags::disabled_by_default(db, structural::FLAG))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    match tokio::task::spawn_blocking(move || {
        Engine::new(&data, &config, flag).process(
            string(&input["text"]),
            input["command"].as_str(),
            structural::Input::Shell,
        )
    })
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
