use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Runner {
    Vitest,
    Jest,
    Pytest,
}

pub(super) fn runner(mut cmd: &str, text: &str, full: bool) -> Option<Runner> {
    let pytest = re!(
        r"(?i)^(?:(?:uv|poetry|pipenv)\s+run\s+)?(?:python[0-9.]{0,5}\s+-m\s+)?(?:pytest|py\.test)\b"
    );
    if pytest.is_match(cmd) {
        return Some(Runner::Pytest);
    }
    for _ in 0..8 {
        let Some(m) = re!(r"^[A-Za-z_][A-Za-z0-9_]{0,63}=\S{0,256}\s+").find(cmd) else {
            break;
        };
        cmd = &cmd[m.end()..];
    }
    let script = full
        && re!(r"(?i)^(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?test(?::\S{1,64})?(?:\s|$)").is_match(cmd);
    if let Some(m) =
        re!(r"(?i)^(?:(?:npx|bunx|pnpx)\s+|(?:pnpm|yarn|npm|bun)\s+(?:exec\s+|dlx\s+)?)").find(cmd)
    {
        cmd = &cmd[m.end()..]
    }
    if re!(r"(?i)^vitest\b").is_match(cmd) {
        return Some(Runner::Vitest);
    }
    if re!(r"(?i)^jest\b").is_match(cmd) {
        return Some(Runner::Jest);
    }
    if script {
        let d = detect::detect(text, None);
        if d.confidence >= 0.5 {
            return match d.kind {
                "test-vitest" => Some(Runner::Vitest),
                "test-jest" => Some(Runner::Jest),
                "test-pytest" => Some(Runner::Pytest),
                _ => None,
            };
        }
    }
    None
}
type Counts<'a> = HashMap<&'a str, usize>;
fn count(m: &Counts, key: &str) -> usize {
    m.get(key).copied().unwrap_or_default()
}
fn sum(m: &Counts, keys: &[&str]) -> usize {
    keys.iter().map(|k| count(m, k)).sum()
}
fn number(s: &str) -> Option<usize> {
    if s.len() > 9 || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}
fn counts(text: &str) -> Option<(Counts<'_>, Option<usize>)> {
    let mut input = text.trim();
    let mut total = None;
    if let Some(body) = input.strip_suffix(')') {
        let (head, n) = body.rsplit_once('(')?;
        total = Some(number(n)?);
        input = head.trim_end();
    }
    let mut result = HashMap::new();
    for part in input.split(['|', ',']) {
        let (n, label) = part.trim().split_once(' ')?;
        let n = number(n)?;
        if !matches!(
            label,
            "passed"
                | "failed"
                | "skipped"
                | "todo"
                | "pending"
                | "total"
                | "obsolete"
                | "written"
                | "updated"
                | "removed"
                | "unchecked"
                | "xfailed"
                | "xpassed"
                | "deselected"
                | "errors"
                | "error"
        ) || matches!(label, "failed" | "errors" | "error") && n > 0
            || result.insert(label, n).is_some()
        {
            return None;
        }
    }
    let total = total.or_else(|| result.get("total").copied());
    Some((result, total))
}
fn totals(s: &str) -> Option<Counts<'_>> {
    let (m, n) = counts(s)?;
    (n? == sum(&m, &["passed", "failed", "skipped", "todo", "pending"])).then_some(m)
}
fn vitest_pass(line: &str) -> Option<Option<bool>> {
    let Some((_, tail)) = line.rsplit_once(" (") else {
        return Some(None);
    };
    if re!(r"^[0-9]{1,6} tests?(?: \| [0-9]{1,6} (?:skipped|todo))*\)(?: \S{1,16})?$")
        .is_match(tail)
    {
        Some(Some(line.starts_with('↓')))
    } else if re!(r"^[0-9]{1,6} (?:tests?|failed)\b").is_match(tail) {
        None
    } else {
        Some(None)
    }
}
fn js<'a>(lines: &[&'a str], vitest: bool) -> Option<Vec<&'a str>> {
    let summary = if vitest {
        re!(r"^(Test Files|Tests|Snapshots|Start at|Duration)\s{1,8}(\S.{0,1024})$")
    } else {
        re!(r"^(Test Suites|Tests|Snapshots|Time):\s{1,16}(\S.{0,256})$")
    };
    let mut fields = HashMap::new();
    let mut kept = vec![];
    let (mut done, mut skipped) = (0, 0);
    for &line in lines {
        if let Some(m) = summary.captures(line) {
            if fields
                .insert(m.get(1)?.as_str(), m.get(2)?.as_str())
                .is_some()
            {
                return None;
            }
            kept.push(line);
        } else if !vitest && re!(r"^Ran all test suites(?: .{0,512})?\.$").is_match(line) {
            kept.push(line);
        } else if !kept.is_empty() {
            return None;
        } else if vitest {
            if re!(r"^RUN\s{1,4}v[0-9]{1,3}(?:\.[0-9]{1,4}){1,3}\S{0,32}(?:\s.{0,1024})?$")
                .is_match(line)
            {
                continue;
            }
            if !re!(r"^[✓✔√↓]\s").is_match(line) {
                return None;
            }
            match vitest_pass(line)? {
                Some(true) => skipped += 1,
                Some(false) => done += 1,
                _ => {}
            }
        } else if re!(r"^PASS\s").is_match(line) {
            done += 1
        } else if !re!(r"^[✓✔√○✎]\s").is_match(line) {
            return None;
        }
    }
    fields.get(if vitest { "Duration" } else { "Time" })?;
    let files = totals(fields.get(if vitest { "Test Files" } else { "Test Suites" })?)?;
    if count(&totals(fields.get("Tests")?)?, "passed") == 0 {
        return None;
    }
    if let Some(s) = fields.get("Snapshots") {
        let (m, n) = counts(s)?;
        if n.is_some_and(|n| n != sum(&m, &["passed", "failed", "skipped", "written", "updated"])) {
            return None;
        }
    }
    if done + skipped != 0
        && (done != count(&files, "passed") || vitest && skipped != count(&files, "skipped"))
    {
        return None;
    }
    Some(kept)
}
fn marks(line: &str) -> Option<&str> {
    let body = if let Some(s) = line.strip_suffix(']') {
        let (t, n) = s.rsplit_once('[')?;
        if !re!(r"^[0-9]{1,3}%$").is_match(n.trim()) {
            return None;
        }
        t.trim_end()
    } else {
        line
    };
    let (name, marks) = body.rsplit_once(' ').unwrap_or(("", body));
    let name = name.trim_end();
    (name.encode_utf16().count() <= 1024
        && !name.contains(char::is_whitespace)
        && re!(r"^[.sxX]{1,4096}$").is_match(marks))
    .then_some(marks)
}
fn pytest<'a>(lines: &[&'a str]) -> Option<Vec<&'a str>> {
    let (&last, rest) = lines.split_last()?;
    let end =
        re!(r"^(.{1,200}) in [0-9]{1,9}(?:\.[0-9]{1,4})?s(?: \([0-9]{1,3}:[0-9]{2}:[0-9]{2}\))?$")
            .captures(last.trim_matches('=').trim())?;
    let (summary, _) = counts(&end[1])?;
    if count(&summary, "passed") == 0 {
        return None;
    }
    let total = sum(
        &summary,
        &["passed", "failed", "skipped", "xfailed", "xpassed"],
    );
    let mut kept = vec![];
    let mut tallies = HashMap::new();
    for &line in rest {
        let banner = re!(
            r"^(?:=+ test session starts =+|(?:platform|rootdir:|configfile:|plugins:|cachedir:|testpaths:|inifile:)\s?.{0,1024})$"
        );
        if banner.is_match(line) {
            continue;
        }
        if let Some(c) =
            re!(r"^collected ([0-9]{1,9}) items?(?: / [0-9]{1,9} (?:deselected|selected))*$")
                .captures(line)
        {
            let rejected = re!(r"/ ([0-9]+) deselected")
                .captures(line)
                .map_or(Some(count(&summary, "deselected")), |m| number(&m[1]))?;
            if summary.get("deselected").is_some_and(|n| *n != rejected)
                || total + rejected != number(&c[1])?
                || re!(r"/ ([0-9]+) selected")
                    .captures(line)
                    .is_some_and(|m| number(&m[1]) != Some(total))
            {
                return None;
            }
            kept.push(line);
        } else if let Some(s) = marks(line) {
            for c in s.chars() {
                let key = match c {
                    '.' => "passed",
                    's' => "skipped",
                    'x' => "xfailed",
                    _ => "xpassed",
                };
                *tallies.entry(key).or_default() += 1;
            }
        } else {
            let verbose = re!(
                r"^\S{1,1024}::\S.{0,2048} (PASSED|SKIPPED|XFAIL|XPASS)(?: \(.{0,200}\))?(?: \[\s{0,3}[0-9]{1,3}%\])?$"
            );
            let label = verbose.captures(line)?;
            let key = match &label[1] {
                "PASSED" => "passed",
                "SKIPPED" => "skipped",
                "XFAIL" => "xfailed",
                _ => "xpassed",
            };
            *tallies.entry(key).or_default() += 1;
        }
    }
    if !tallies.is_empty()
        && ["passed", "skipped", "xfailed", "xpassed"]
            .iter()
            .any(|k| count(&tallies, k) != count(&summary, k))
    {
        return None;
    }
    kept.push(last);
    Some(kept)
}
impl Runner {
    pub(super) fn render(self, text: &str) -> Option<String> {
        let plain = re!(r"\x1b\][^\x07\x1b]{0,512}(?:\x07|\x1b\\)").replace_all(text, "");
        let plain = re!(r"\x1b\[[0-?]{0,32}[ -/]{0,4}m").replace_all(&plain, "");
        if plain.contains('\x1b') {
            return None;
        }
        let mut lines = vec![];
        for s in plain.split('\n').map(bare) {
            if s.contains('\r') {
                return None;
            }
            if !s.trim().is_empty() {
                lines.push(s.trim())
            }
        }
        let kept = match self {
            Self::Pytest => pytest(&lines)?,
            _ => js(&lines, self == Self::Vitest)?,
        };
        let omitted = lines.len() - kept.len();
        let text = kept.join("\n");
        if omitted == 0 || render::failed(&text) {
            return None;
        }
        Some(format!("[{omitted} progress lines omitted]\n{text}"))
    }
}
