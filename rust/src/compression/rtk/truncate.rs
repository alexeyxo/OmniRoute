use super::*;
use regex::Regex;
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:-{3}[ \t]+\S.*-{3}|={3}[ \t]+\S.*={3}|<file[ \t][^>]*>)[ \t]*$").unwrap()
});
static MARK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[rtk:truncated [0-9]+ lines\]").unwrap());

pub(super) struct Limits {
    pub lines: usize,
    pub chars: usize,
    pub head: usize,
    pub tail: usize,
}
fn freq(re: &Regex, lines: &[&str]) -> Option<usize> {
    let n = lines.iter().filter(|l| re.is_match(l)).count();
    (n > 0 && n * 2 <= lines.len()).then_some(n)
}
fn units(s: &str) -> usize {
    s.encode_utf16().count()
}
// Keep valid Unicode when a JS slice boundary falls inside a surrogate pair.
fn prefix(s: &str, cap: usize) -> &str {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        n += c.len_utf16();
        if n > cap {
            return &s[..i];
        }
    }
    s
}
fn by_chars(text: String, limit: usize, patterns: &[&Regex], count: usize) -> String {
    const MARKER: &str = "\n[rtk:truncated by chars]\n";
    if limit == 0 || units(&text) <= limit {
        return text;
    }
    if limit <= MARKER.len() {
        return MARKER[..limit].to_owned();
    }
    let budget = limit - MARKER.len();
    let lines = text.split('\n').collect::<Vec<_>>();
    let mut ranked = patterns
        .iter()
        .filter_map(|r| freq(r, &lines).map(|n| (n, r)))
        .collect::<Vec<_>>();
    ranked.sort_by_key(|v| v.0);
    let mut seen = HashSet::new();
    let mut forced = vec![];
    let mut cost = 0;
    for (_, r) in ranked {
        for &line in &lines {
            if !seen.contains(line) && r.is_match(line) && cost + units(line) < budget / 2 {
                seen.insert(line);
                cost += units(line) + 1;
                forced.push(line);
            }
        }
    }
    let rest = budget - cost;
    let head_len = (rest as f64 * 0.55).ceil() as usize;
    let head = prefix(&text, head_len);
    let head = head.rfind('\n').map_or(head, |i| &head[..=i]);
    let mut n = 0;
    let mut start = text.len();
    for (i, c) in text.char_indices().rev() {
        n += c.len_utf16();
        if n > rest - head_len {
            break;
        }
        start = i;
    }
    let tail = &text[start..];
    let tail = tail.split_once('\n').map_or(tail, |(_, t)| t);
    let extra = forced
        .into_iter()
        .filter(|l| !head.contains(l) && !tail.contains(l))
        .collect::<Vec<_>>()
        .join("\n");
    let sep = if extra.is_empty() { "" } else { "\n" };
    let result = format!("{head}{MARKER}{extra}{sep}{tail}");
    let kept = result
        .split('\n')
        .filter(|l| !l.starts_with("[rtk:"))
        .count();
    MARK.replace(
        &result,
        format!("[rtk:truncated {} lines]", count.saturating_sub(kept)),
    )
    .into_owned()
}
impl Limits {
    pub fn apply(&self, text: &str, patterns: &[Regex]) -> Option<String> {
        let lines: Vec<_> = text
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        let over = self.lines > 0 && lines.len() > self.lines;
        if !over && (self.chars == 0 || units(text) <= self.chars) {
            return None;
        }
        let mut starts = vec![];
        if over {
            for (i, line) in lines.iter().enumerate() {
                if HEADER.is_match(line.trim()) {
                    starts.push(i)
                }
            }
        }
        let active = patterns
            .iter()
            .filter(|p| freq(p, &lines).is_some())
            .collect::<Vec<_>>();
        let output = if starts.len() >= 2 {
            if starts[0] > 0 {
                starts.insert(0, 0)
            }
            let budget = (self.lines / starts.len()).max(3);
            let part = Limits {
                lines: budget,
                chars: 0,
                head: budget / 3,
                tail: budget / 3,
            };
            starts.push(lines.len());
            starts
                .windows(2)
                .map(|w| {
                    let segment = lines[w[0]..w[1]].join("\n");
                    part.apply(&segment, patterns).unwrap_or(segment)
                })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            let head = self.head.min(lines.len());
            let mut selected = lines[..head].to_vec();
            let mut seen = selected.iter().copied().collect::<HashSet<_>>();
            for &line in &lines {
                if active.iter().any(|p| p.is_match(line)) && seen.insert(line) {
                    selected.push(line)
                }
            }
            for &line in &lines[lines.len().saturating_sub(self.tail).max(head)..] {
                if seen.insert(line) {
                    selected.push(line)
                }
            }
            let marker = format!("[rtk:truncated {} lines]", lines.len() - selected.len());
            selected.insert(head, &marker);
            selected.join("\n")
        };
        Some(by_chars(output, self.chars, &active, lines.len()))
    }
}
