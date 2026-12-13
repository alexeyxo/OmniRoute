use super::*;
use regex::{Regex, RegexBuilder};
use std::collections::HashMap;

pub(super) fn command_id(command: &str) -> String {
    static SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^a-z0-9]+").unwrap());
    SEP.replace_all(&command.to_lowercase(), "-")
        .trim_matches('-')
        .to_owned()
}
fn escape(text: &str) -> String {
    let mut s = String::with_capacity(text.len());
    for c in text.chars() {
        if r"$()*+.?[\]^{|}".contains(c) {
            s.push('\\')
        }
        s.push(c);
    }
    s
}
fn pattern(text: &str) -> String {
    escape(text)
        .replace("<N>", r"[\S]+")
        .replace("<PKG>", r"[\S]+")
        .replace("<CODE>", "[A-Z][A-Z0-9]+")
}
fn normalize(line: &str) -> String {
    normalize_for(line, true)
}
pub(super) fn normalize_for(line: &str, discover: bool) -> String {
    // Match the JS word boundaries (ASCII), with Unicode whitespace folding.
    static RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        [
            (
                r"(?-u:\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?)",
                "<N>",
            ),
            (
                r"\[[0-9]{4}-[0-9]{2}-[0-9]{2}\s+[0-9]{2}:[0-9]{2}:[0-9]{2}\]",
                "[<N>]",
            ),
            (r"(?-u:\b[0-9a-fA-F]{6,40}\b)", "<N>"),
            (r"(?-u:\bv?\d+\.\d+\.\d+(?:\.\d+)*\b)", "<N>"),
            (r"(?-u:\b\d+\b)", "<N>"),
            (r"(?-u:\w[\w.-]{0,128}@(?:<N>|\d[\w.-]{0,64}))", "<PKG>@<N>"),
            (r"(?-u:\bE[A-Z0-9]{2,}\b)", "<CODE>"),
            (r"(?i-u:\b\d+(?:\.\d+)?(?:ms|[smhd]|[kmg]b?)\b)", "<N>"),
            (r"(?i-u:<N>(?:ms|[smhd]|[kmg]b?)\b)", "<N>"),
            (r"\s+", " "),
        ]
        .into_iter()
        .map(|(s, r)| (Regex::new(s).unwrap(), r))
        .collect()
    });
    let mut text = line.to_owned();
    for (i, (re, replacement)) in RULES.iter().enumerate() {
        if !discover && (5..9).contains(&i) {
            continue;
        }
        if let std::borrow::Cow::Owned(new) = re.replace_all(&text, *replacement) {
            text = new
        }
    }
    text
}

#[derive(Default)]
pub(super) struct Stats {
    count: usize,
    // hits and the most recent sample seen, so duplicates within one
    // output do not increase the hit count.
    hits: HashMap<String, (usize, usize)>,
    lines: HashSet<String>,
    errors: Vec<String>,
    summaries: Vec<String>,
    classified: HashSet<(bool, String)>,
}

impl Stats {
    pub(super) fn observe(&mut self, output: &str, learn: bool) {
        static ERROR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i-u)\b(?:ERR!|error\s*[:/]|failed?\b|failure\b|critical\b|exception\b|fatal\b|panic\b)").unwrap()
        });
        static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i-u)\b(?:success(?:ful(?:ly)?)?|done|complete(?:d)?|built|added|installed|finished?|passed?)\b").unwrap()
        });
        self.count += 1;
        for line in output.split('\n').map(str::trim).filter(|l| !l.is_empty()) {
            let norm = normalize(line);
            let (hits, last) = self.hits.entry(norm.clone()).or_default();
            if *last != self.count {
                *hits += 1;
                *last = self.count;
            }
            if learn && self.lines.insert(line.to_owned()) {
                let error = ERROR.is_match(line);
                if (error || SUMMARY.is_match(line))
                    && self.classified.insert((error, norm.clone()))
                {
                    let patterns = if error {
                        &mut self.errors
                    } else {
                        &mut self.summaries
                    };
                    patterns.push(pattern(&norm));
                }
            }
        }
    }

    pub(super) fn report(self, command: Option<&str>) -> Value {
        let mut candidates: Vec<_> = self
            .hits
            .into_iter()
            .filter(|(_, (hits, _))| *hits > 1)
            .map(|(norm, (hits, _))| (format!("^{}", pattern(&norm)), hits))
            .collect();
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| COLLATOR.compare(&a.0, &b.0)));
        let count = self.count;
        let Some(command) = command else {
            let candidates: Vec<_> = candidates
                .into_iter()
                .map(|(pattern, hits)| json!({"pattern":pattern,"hits":hits}))
                .collect();
            return json!({"sampleCount":count,"candidates":candidates});
        };
        let id = command_id(command);
        let id = if id.is_empty() { "unknown" } else { &id };
        let parts = command
            .split_whitespace()
            .map(escape)
            .collect::<Vec<_>>()
            .join(r"\s+");
        let description = if count == 0 {
            format!("Auto-suggested filter for '{command}' (0 samples — no rules derived).")
        } else {
            format!("Auto-suggested filter for '{command}' learned from {count} sample(s).")
        };
        // Compare against actual lines: a prefix can match both noise and
        // a longer error line, even when their normalized forms differ.
        let include: Vec<_> = self.errors.iter().chain(&self.summaries).collect();
        let compile = |p: &str| RegexBuilder::new(p).case_insensitive(true).build().ok();
        let keep: Vec<_> = include.iter().filter_map(|p| compile(p)).collect();
        let preserved: Vec<_> = self
            .lines
            .iter()
            .filter(|line| keep.iter().any(|re| re.is_match(line)))
            .collect();
        let threshold = count.div_ceil(2).max(2);
        let drop: Vec<_> = candidates
            .into_iter()
            .filter(|(_, n)| *n >= threshold)
            .map(|(p, _)| p)
            .filter(|p| {
                compile(p).is_some_and(|re| !preserved.iter().any(|line| re.is_match(line)))
            })
            .collect();
        json!({"command":command,"sampleCount":count,"filter":{
            "id":format!("suggested-{id}"),"label":command,"description":description,"category":"generic","priority":50,
            "match":{"outputTypes":[],"commands":[format!(r"^{parts}\b")],"patterns":[]},
            "rules":{"stripAnsi":true,"dropPatterns":drop,"collapsePatterns":[],"includePatterns":include,
                "deduplicate":true,"maxLines":200,"headLines":30,"tailLines":40,"onEmpty":format!("{id}: ok")},
            "preserve":{"errorPatterns":self.errors,"summaryPatterns":self.summaries},
            "_meta":{"learnedFromSamples":count,"dropThreshold":0.5}
        }})
    }
}
