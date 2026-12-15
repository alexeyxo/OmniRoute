use super::*;

pub(super) fn json_command(cmd: &str) -> bool {
    if re!(r"(?i)^jq\b|^cat\s.*\.json\b").is_match(cmd) {
        return true;
    }
    re!(r"(?i)^aws\b").is_match(cmd)
        && re!(r"(?i)(?:^|\s)--output(?:=|\s+)(\S+)")
            .captures(cmd)
            .is_none_or(|c| c[1].trim_matches(['\'', '"']).eq_ignore_ascii_case("json"))
}
pub(super) fn compact(text: &str) -> Option<String> {
    // Validate the document without serializing Value: large integers,
    // duplicate keys, exponents and escapes must survive byte-for-byte.
    serde_json::from_str::<IgnoredAny>(text).ok()?;
    let mut out = String::with_capacity(text.len());
    let (mut quoted, mut escape) = (false, false);
    for c in text.chars() {
        if !quoted && matches!(c, ' ' | '\r' | '\n' | '\t') {
            continue;
        }
        out.push(c);
        if escape {
            escape = false
        } else if quoted && c == '\\' {
            escape = true
        } else if c == '"' {
            quoted = !quoted
        }
    }
    Some(out)
}
pub(super) fn docker(cmd: &str) -> bool {
    let mut words = cmd.split_whitespace().take(64);
    if !words
        .next()
        .is_some_and(|v| v.eq_ignore_ascii_case("docker"))
    {
        return false;
    }
    let sub = words.next().unwrap_or_default();
    if !sub.eq_ignore_ascii_case("compose") {
        return sub.eq_ignore_ascii_case("logs");
    }
    while let Some(word) = words.next() {
        if !word.starts_with('-') {
            return word.eq_ignore_ascii_case("logs");
        }
        if matches!(
            word,
            "-f" | "--file"
                | "-p"
                | "--project-name"
                | "--project-directory"
                | "--profile"
                | "--env-file"
                | "--ansi"
                | "--progress"
                | "--parallel"
        ) {
            words.next();
        }
    }
    false
}
fn level(line: &str) -> Option<&str> {
    let prefix = re!(r"^(?-u:[\w.-]{1,64}) {1,32}\| ?");
    let stamp = re!(
        r"^[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}:[0-9]{2}(?:[.,][0-9]{1,9})?(?:Z|[+-][0-9]{2}:?[0-9]{2})?[ \t]{1,8}"
    );
    let mut rest = bare(line);
    for re in [prefix, stamp] {
        if let Some(m) = re.find(rest) {
            rest = &rest[m.end()..]
        }
    }
    let severity = re!(
        r"(?i)^\[?(TRACE|DEBUG|INFO|NOTICE|WARNING|WARN|ERROR|ERR|FATAL|CRITICAL|PANIC|SEVERE)\]?(?:[\s:|-]|$)"
    );
    severity.captures(rest)?.get(1).map(|m| m.as_str())
}
fn routine(line: &str) -> bool {
    let important = re!(
        r"(?i-u)\b(?:result|started|starting|listening|ready|completed?|finished|succe(?:ss|eded|ssful(?:ly)?)|done|exit(?:ed|ing)?|stopped|shutdown|shutting down|passed|summary|total)\b"
    );
    level(line).is_some_and(|l| {
        matches!(
            l.to_ascii_uppercase().as_str(),
            "TRACE" | "DEBUG" | "INFO" | "NOTICE"
        )
    }) && !rules::SEVERITY.is_match(line)
        && !important.is_match(line)
}
pub(super) fn logs(text: &str) -> Option<String> {
    let mut lines = text.split('\n').peekable();
    let mut out = vec![];
    while let Some(line) = lines.next() {
        if re!(r"^\[[0-9]{1,9} (?:repetitions omitted|repetições omitidas)\]$").is_match(bare(line))
        {
            return None;
        }
        let mut n = 1;
        while lines.next_if_eq(&line).is_some() {
            n += 1;
        }
        let continuation = lines.peek().is_some_and(|next| level(next).is_none());
        let count = n - usize::from(continuation);
        if count >= 3 && routine(line) {
            out.push(line.to_owned());
            out.push(format!("[{} repetitions omitted]", count - 1));
            if continuation {
                out.push(line.to_owned())
            }
        } else {
            out.extend(std::iter::repeat_n(line.to_owned(), n))
        }
    }
    Some(out.join("\n"))
}
fn numbered(cmd: &str) -> bool {
    let mut words = cmd.split_whitespace().take(128);
    let opts = match words
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "rg" => "efgmABCjMrtTEd",
        "grep" | "egrep" | "fgrep" => "efmABCdD",
        _ => return true,
    };
    let mut on = false;
    for word in words {
        if matches!(word, "--" | "|" | "||" | "&&" | ";" | "&") {
            break;
        }
        if word.starts_with("--") {
            match word.split('=').next().unwrap_or_default() {
                "--line-number" | "--vimgrep" => on = true,
                "--no-line-number" => on = false,
                _ => {}
            }
        } else if let Some(cluster) = word
            .strip_prefix('-')
            .filter(|s| s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
        {
            for flag in cluster.chars() {
                match flag {
                    'n' => on = true,
                    'N' => on = false,
                    c if opts.contains(c) => break,
                    _ => {}
                }
            }
        }
    }
    on
}
fn hit(line: &str) -> Option<(&str, &str)> {
    let (path, rest) = bare(line).split_once(':')?;
    let (n, _) = rest.split_once(':')?;
    (!path.is_empty() && (1..=9).contains(&n.len()) && n.bytes().all(|c| c.is_ascii_digit()))
        .then_some((path, rest))
}
fn header(s: &str) -> bool {
    re!(r"^Found [0-9]{1,9} (?:matching )?(?:lines?|matches|match)\b.{0,80}$").is_match(s)
}
pub(super) fn search_start(text: &str) -> bool {
    let mut lines = text.split('\n');
    let line = bare(lines.next().unwrap_or_default());
    hit(line).is_some() || header(line) && lines.next().and_then(hit).is_some()
}
pub(super) fn search(text: &str, cmd: &str) -> Option<String> {
    if !numbered(cmd) {
        return None;
    }
    let mut lines = text.split_terminator('\n').map(bare).collect::<Vec<_>>();
    let head = lines.first().copied().filter(|s| header(s));
    let footer = lines
        .last()
        .copied()
        .filter(|s| re!(r"^\[Showing results with pagination = [^\]]{0,160}\]$").is_match(s));
    if footer.is_some() {
        lines.pop();
        if lines.last() == Some(&"") {
            lines.pop();
        }
    }
    let body = lines.get(usize::from(head.is_some())..)?;
    if body.is_empty() {
        return None;
    }
    let mut groups = HashMap::new();
    let mut files = vec![];
    for line in body {
        let (path, rest) = hit(line)?;
        let group = groups.entry(path).or_insert_with(|| {
            files.push(path);
            Vec::new()
        });
        group.push(rest);
    }
    let mut out = vec![
        head.map(str::to_owned)
            .unwrap_or_else(|| format!("{} matches in {} files", body.len(), files.len())),
    ];
    for path in files {
        let hits = &groups[path];
        out.push(format!("{path} ({})", hits.len()));
        out.extend(hits.iter().take(5).map(|s| format!("  {s}")));
        if hits.len() > 5 {
            out.push(format!("  (+{} omitted)", hits.len() - 5))
        }
    }
    if let Some(s) = footer {
        out.push(s.to_owned())
    }
    Some(out.join("\n"))
}
