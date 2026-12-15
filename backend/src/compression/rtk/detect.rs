use super::*;
use regex::{Regex, RegexBuilder};

struct Pattern {
    source: &'static str,
    regex: Regex,
}
impl Pattern {
    fn new(v: &'static Value) -> Self {
        let source = string(&v["source"]);
        let flags = string(&v["flags"]);
        let regex = RegexBuilder::new(&source.replace(r"\/", "/").replace(r"\b", r"(?-u:\b)"))
            .case_insensitive(flags.contains('i'))
            .multi_line(flags.contains('m'))
            .crlf(true)
            .build()
            .expect("RTK detector");
        Self { source, regex }
    }
}
struct Detector {
    kind: &'static str,
    category: &'static str,
    command: Vec<Pattern>,
    content: Vec<Pattern>,
}
static DETECTORS: LazyLock<Vec<Detector>> = LazyLock::new(|| {
    entries(&RTK["detection"]["detectors"])
        .iter()
        .map(|v| Detector {
            kind: string(&v["type"]),
            category: string(&v["category"]),
            command: entries(&v["command"]).iter().map(Pattern::new).collect(),
            content: entries(&v["content"]).iter().map(Pattern::new).collect(),
        })
        .collect()
});
static PREFIX: LazyLock<Pattern> = LazyLock::new(|| Pattern::new(&RTK["detection"]["prefix"]));

// Only top-level &&, || and ; separate commands. A single pipe stays
// attached to the command whose output is being classified.
pub(super) fn last_segment(cmd: &str) -> &str {
    let mut chars = cmd.char_indices().peekable();
    let (mut start, mut last, mut depth, mut quote) = (0, None, 0, None);
    while let Some((i, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None
            } else if q == '"' && c == '$' && chars.next_if(|(_, c)| *c == '(').is_some() {
                depth += 1
            }
        } else if depth > 0 {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
        } else if matches!(c, '\'' | '"' | '`') {
            quote = Some(c)
        } else if c == '(' {
            depth += 1
        } else if c == ';'
            || (matches!(c, '&' | '|') && chars.next_if(|(_, ch)| *ch == c).is_some())
        {
            let segment = cmd[start..i].trim();
            if !segment.is_empty() {
                last = Some(segment)
            }
            start = i + if c == ';' { 1 } else { 2 };
        }
    }
    let end = cmd[start..].trim();
    if end.is_empty() {
        last.unwrap_or(cmd)
    } else {
        end
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Detection<'a> {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub command: Option<&'a str>,
    pub confidence: f64,
    category: &'static str,
    matched_patterns: Vec<&'static str>,
}
pub(super) fn detect<'a>(text: &'a str, cmd: Option<&'a str>) -> Detection<'a> {
    let command = cmd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            text.split('\n').take(4).find_map(|line| {
                let s = line.trim();
                let s = s
                    .strip_prefix('$')
                    .filter(|rest| rest.starts_with(char::is_whitespace))
                    .map_or(s, str::trim_start);
                PREFIX.regex.is_match(s).then(|| last_segment(s))
            })
        })
        .map(last_segment);
    let mut best = None;
    let mut score = 0.;
    for d in DETECTORS.iter() {
        let matched = command.and_then(|cmd| d.command.iter().find(|p| p.regex.is_match(cmd)));
        let content = d
            .content
            .iter()
            .filter(|p| p.regex.is_match(text))
            .collect::<Vec<_>>();
        let confidence =
            ((if matched.is_some() { 0.55 } else { 0. }) + 0.25 * content.len() as f64).min(1.);
        if confidence > score {
            best = Some(Detection {
                kind: d.kind,
                category: d.category,
                command,
                confidence,
                matched_patterns: matched
                    .into_iter()
                    .chain(content)
                    .map(|p| p.source)
                    .collect(),
            });
            score = confidence;
            if score == 1. {
                break;
            }
        }
    }
    best.unwrap_or(Detection {
        kind: "unknown",
        category: "generic",
        command,
        confidence: if command.is_some() { 0.35 } else { 0.1 },
        matched_patterns: vec![],
    })
}
