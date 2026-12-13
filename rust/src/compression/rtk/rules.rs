use super::*;
use fancy_regex::{Regex, RegexBuilder};

// Limits apply to the work done by the import preview, including intermediate
// replacements. Filter input is data, never a shell command.
const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const LIMIT: &str = "RTK inline test exceeds the processing limit";
static UNSAFE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\([^()]*(?:[+*]|\{[0-9]+,\})[^()]*\)\s*(?:[+*]|\{[0-9]+,\})").unwrap()
});
static ANSI: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap());
static SEVERITY: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(&format!("(?i){}", string(&RTK["severity"]))).unwrap());
static OUTCOME: LazyLock<regex::Regex> = LazyLock::new(|| {
    let words = entries(&RTK["status"])
        .iter()
        .map(string)
        .collect::<Vec<_>>()
        .join("|");
    regex::Regex::new(&format!(r"^[ \t]*[A-Z][A-Z0-9_]*(?:[ \t]*[=:][ \t]*\S+)?[ \t]*$|(?i)(?:^|[^a-z0-9])(?:{words}|exit(?:ed)?(?:\s*code)?(?:\s*[:=])?\s*0|elided|omitted|truncated)(?:$|[^a-z0-9])|^\s*\[(?:rtk|dedup|ccr|compressed)(?:$|[^a-z0-9])|\[\s*\.\.\.")).unwrap()
});

fn compile(
    id: &str,
    field: &str,
    pattern: &str,
    insensitive: bool,
    multiline: bool,
) -> Result<Regex, String> {
    if UNSAFE.is_match(pattern) {
        return Err(format!("filter '{id}' has an unsafe regex in {field}"));
    }
    RegexBuilder::new(pattern)
        .case_insensitive(insensitive)
        .multi_line(multiline)
        .backtrack_limit(100_000)
        .delegate_size_limit(1024 * 1024)
        .build()
        .map_err(|_| format!("filter '{id}' has an invalid regex in {field}"))
}

struct MatchOutput<'a> {
    pattern: Regex,
    unless: Option<Regex>,
    message: &'a str,
}
pub(super) struct Rules<'a> {
    definition: &'a Value,
    strip: Vec<Regex>,
    keep: Vec<Regex>,
    replace: Vec<(Regex, &'a str)>,
    output: Vec<MatchOutput<'a>>,
}

impl<'a> Rules<'a> {
    pub(super) fn parse(id: &str, definition: &'a Value) -> Result<Self, String> {
        if !entries(&definition["strip_lines_matching"]).is_empty()
            && !entries(&definition["keep_lines_matching"]).is_empty()
        {
            return Err(format!(
                "filter '{id}' cannot combine strip_lines_matching with keep_lines_matching"
            ));
        }
        compile(
            id,
            "match_command",
            string(&definition["match_command"]),
            false,
            false,
        )?;
        let patterns = |field: &str| {
            entries(&definition[field])
                .iter()
                .map(|p| compile(id, field, string(p), true, false))
                .collect::<Result<Vec<_>, String>>()
        };
        let strip = patterns("strip_lines_matching")?;
        let keep = patterns("keep_lines_matching")?;
        let mut replace = vec![];
        for r in entries(&definition["replace"]) {
            replace.push((
                compile(id, "replace.pattern", string(&r["pattern"]), false, false)?,
                string(&r["replacement"]),
            ));
        }
        let mut output = vec![];
        for r in entries(&definition["match_output"]) {
            output.push(MatchOutput {
                pattern: compile(
                    id,
                    "match_output.pattern",
                    string(&r["pattern"]),
                    true,
                    true,
                )?,
                unless: r["unless"]
                    .as_str()
                    .map(|u| compile(id, "match_output.unless", u, true, true))
                    .transpose()?,
                message: string(&r["message"]),
            })
        }
        Ok(Self {
            definition,
            strip,
            keep,
            replace,
            output,
        })
    }
    pub(super) fn run(&self, input: &str, budget: &mut usize) -> Result<String, String> {
        let d = self.definition;
        let mut lines: Vec<_> = input
            .split_terminator('\n')
            .map(|line| {
                let line = line.strip_suffix('\r').unwrap_or(line);
                if d["strip_ansi"] == true {
                    ANSI.replace_all(line, "").into_owned()
                } else {
                    line.to_owned()
                }
            })
            .collect();
        for (pattern, replacement) in &self.replace {
            let mut size = 0;
            for line in &mut lines {
                spend(budget, line.len() + 1)?;
                *line = substitute(pattern, line, replacement, budget)?;
                size += line.len() + 1;
                if size > OUTPUT_LIMIT {
                    return Err(LIMIT.into());
                }
            }
        }
        if !self.output.is_empty() {
            let text = lines.join("\n");
            for rule in &self.output {
                spend(budget, text.len() + 1)?;
                if rule.pattern.is_match(&text).map_err(|_| LIMIT)?
                    && !rule
                        .unless
                        .as_ref()
                        .map(|u| u.is_match(&text).map_err(|_| LIMIT))
                        .transpose()?
                        .unwrap_or(false)
                {
                    spend(budget, rule.message.len())?;
                    return Ok(rule.message.to_owned());
                }
            }
        }
        if !self.strip.is_empty() || !self.keep.is_empty() {
            let keep = !self.keep.is_empty();
            let patterns = if keep { &self.keep } else { &self.strip };
            let mut selected = Vec::with_capacity(lines.len());
            let mut matched = false;
            for line in &lines {
                spend(budget, (line.len() + 1).saturating_mul(patterns.len()))?;
                let mut hit = keep && SEVERITY.is_match(line);
                for re in patterns {
                    if hit {
                        break;
                    }
                    hit = re.is_match(line).map_err(|_| LIMIT)?;
                }
                matched |= hit;
                selected.push(hit == keep || OUTCOME.is_match(line));
            }
            if !keep || matched {
                let mut iter = selected.into_iter();
                lines.retain(|_| iter.next().unwrap());
            }
        }
        let limit = |k: &str| d[k].as_f64().map(|n| n as usize);
        if let Some(max) = limit("truncate_lines_at").filter(|n| *n > 0) {
            for line in &mut lines {
                if line.chars().count() > max {
                    let suffix = if max > 3 { "..." } else { "" };
                    *line = line.chars().take(max - suffix.len()).collect::<String>() + suffix;
                }
            }
        }
        let head = limit("head_lines");
        let tail = limit("tail_lines");
        if head.is_some() || tail.is_some() {
            let start = head.unwrap_or(0);
            let end = lines.len().saturating_sub(tail.unwrap_or(0));
            if start < end {
                lines.splice(start..end, [format!("... ({} lines omitted)", end - start)]);
            }
        }
        if let Some(max) = limit("max_lines")
            && lines.len() > max
        {
            let dropped = lines.len() - max;
            lines.truncate(max);
            lines.push(format!("... ({dropped} lines truncated)"));
        }
        let text = lines.join("\n");
        let out = if text.trim().is_empty() && !string(&d["on_empty"]).is_empty() {
            string(&d["on_empty"]).to_owned()
        } else {
            text
        };
        spend(budget, out.len())?;
        Ok(out)
    }
}

fn spend(remaining: &mut usize, n: usize) -> Result<(), String> {
    *remaining = remaining.checked_sub(n).ok_or(LIMIT)?;
    Ok(())
}

// JavaScript String.replace consumes up to two digits after '$' and leaves
// adjacent letters alone. Rust's default expander would read "$1ms" as a name.
fn substitute(
    re: &Regex,
    text: &str,
    replacement: &str,
    budget: &mut usize,
) -> Result<String, String> {
    let mut out = String::new();
    let mut last = 0;
    for captures in re.captures_iter(text) {
        let captures = captures.map_err(|_| LIMIT)?;
        let whole = captures.get(0).unwrap();
        out.push_str(&text[last..whole.start()]);
        let mut rest = replacement;
        spend(budget, replacement.len() + 1)?;
        while let Some((plain, token)) = rest.split_once('$') {
            out.push_str(plain);
            let mut used = 1;
            let expansion = match token.as_bytes().first() {
                Some(b'$') => Some("$"),
                Some(b'&') => Some(whole.as_str()),
                Some(b'\x60') => Some(&text[..whole.start()]),
                Some(b'\'') => Some(&text[whole.end()..]),
                Some(b'0'..=b'9') => {
                    let index = (1..=2)
                        .rev()
                        .filter_map(|n| token.get(..n)?.parse::<usize>().ok().map(|i| (n, i)))
                        .find(|(_, i)| *i > 0 && *i < re.captures_len());
                    index.map(|(n, i)| {
                        used = n;
                        captures.get(i).map(|m| m.as_str()).unwrap_or("")
                    })
                }
                Some(b'<') if re.capture_names().any(|n| n.is_some()) => {
                    token[1..].split_once('>').map(|(name, _)| {
                        used = name.len() + 2;
                        captures.name(name).map(|m| m.as_str()).unwrap_or("")
                    })
                }
                _ => None,
            };
            if let Some(expanded) = expansion {
                spend(budget, expanded.len())?;
                out.push_str(expanded);
                rest = &token[used..];
            } else {
                out.push('$');
                rest = token
            }
        }
        out.push_str(rest);
        if out.len() > OUTPUT_LIMIT {
            return Err(LIMIT.into());
        }
        last = whole.end();
    }
    out.push_str(&text[last..]);
    Ok(out)
}
