use super::*;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Ls,
    Find,
    Tree,
    Native,
}

fn producer(cmd: &str) -> Option<&str> {
    let mut chars = cmd.char_indices().peekable();
    let (mut quote, mut start, mut first) = (None, 0, None);
    while let Some((i, c)) = chars.next() {
        match quote {
            Some(q) if q == c => quote = None,
            Some('"') | None if c == '\\' => {
                chars.next();
            }
            None if matches!(c, '\'' | '"') => quote = Some(c),
            None if c == '|' && chars.next_if(|(_, next)| *next == '|').is_none() => {
                let stage = &cmd[start..i];
                if first.is_none() {
                    first = Some(stage)
                } else if !passthrough(stage) {
                    return None;
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    match first {
        None => Some(cmd),
        Some(s) => passthrough(&cmd[start..]).then_some(s),
    }
}
fn program(stage: &str) -> &str {
    stage
        .split_whitespace()
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("")
}
fn passthrough(stage: &str) -> bool {
    matches!(program(stage), "head" | "tail" | "sort" | "uniq" | "cat")
}
pub(super) fn command(cmd: &str) -> Option<Kind> {
    let stage = producer(cmd)?;
    let args = stage
        .split_whitespace()
        .take(256)
        .skip(1)
        .collect::<Vec<_>>();
    match program(stage) {
        "ls" => {
            if !args
                .iter()
                .any(|s| s.contains('l') && re!(r"^-[A-Za-z0-9]+$").is_match(s))
            {
                return None;
            }
            for (i, arg) in args.iter().enumerate() {
                let mut parts = arg.splitn(2, '=');
                let name = parts.next()?;
                if name.starts_with("--time-") && "--time-style".starts_with(name) {
                    let style = parts.next().or_else(|| args.get(i + 1).copied());
                    return (style == Some("long-iso")).then_some(Kind::Ls);
                }
            }
            Some(Kind::Ls)
        }
        "find"
            if !args.iter().any(|a| {
                matches!(
                    *a,
                    "-ls"
                        | "-fls"
                        | "-printf"
                        | "-fprintf"
                        | "-print0"
                        | "-fprint0"
                        | "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-delete"
                )
            }) =>
        {
            Some(Kind::Find)
        }
        "tree"
            if !args.iter().any(|a| {
                re!(r"^-[A-Za-z]*[fFshpugDQiJXHS]").is_match(a)
                    || matches!(
                        a.split('=').next(),
                        Some(
                            "--json"
                                | "--xml"
                                | "--html"
                                | "--du"
                                | "--inodes"
                                | "--device"
                                | "--si"
                                | "--fromfile"
                                | "--timefmt"
                                | "--fflinks"
                        )
                    )
            }) =>
        {
            Some(Kind::Tree)
        }
        _ => None,
    }
}
fn lines(text: &str) -> Option<Vec<&str>> {
    let mut lines = text.split('\n').collect::<Vec<_>>();
    let last = lines.pop()?;
    if last.ends_with('\r') {
        return None;
    }
    let cr = lines.first().is_some_and(|s| s.ends_with('\r'));
    for line in &mut lines {
        if line.ends_with('\r') != cr {
            return None;
        }
        *line = bare(line);
    }
    if !last.is_empty() {
        lines.push(last)
    }
    (!lines.is_empty()).then_some(lines)
}
fn path(s: &str) -> bool {
    !s.is_empty()
        && s.encode_utf16().count() <= 4096
        && s.trim() == s
        && !s.starts_with("- ")
        && !s.starts_with("* ")
        && !s.contains(": ")
        && !re!(r":[0-9]+:").is_match(s)
        && (s.contains(['/', '\\']) || s.contains('.') && !s.contains(char::is_whitespace))
}
fn header(s: &str) -> Option<usize> {
    re!(r"^Found ([0-9]{1,9}) files?$").captures(s)?[1]
        .parse()
        .ok()
}
pub(super) fn looks_native(text: &str) -> bool {
    let line = first(text);
    header(line).is_some() || path(line)
}

fn paths(mut lines: &[&str], native: bool) -> Option<Vec<String>> {
    let mut out = vec![];
    if native && let Some(n) = header(lines.first()?) {
        if n != lines.len() - 1 {
            return None;
        }
        out.push(lines[0].to_owned());
        lines = &lines[1..];
    }
    if lines.is_empty() {
        return None;
    }
    let mut seen = HashMap::new();
    let mut groups: Vec<(&str, Vec<&str>)> = vec![];
    for &s in lines {
        if !path(s) {
            return None;
        }
        let at = s.rfind(['/', '\\']).map_or(0, |i| i + 1);
        let (dir, name) = s.split_at(if at == s.len() { 0 } else { at });
        let idx = if native {
            groups
                .last()
                .filter(|g| g.0 == dir)
                .map(|_| groups.len() - 1)
        } else {
            seen.get(dir).copied()
        };
        let idx = idx.unwrap_or_else(|| {
            let i = groups.len();
            groups.push((dir, vec![]));
            seen.insert(dir, i);
            i
        });
        groups[idx].1.push(name);
    }
    for (dir, names) in groups {
        if dir.is_empty() || names.len() < 3 {
            out.extend(names.iter().map(|s| format!("{dir}{s}")))
        } else {
            out.push(format!("{dir} ({})", names.len()));
            out.extend(names.iter().map(|s| format!("  {s}")))
        }
    }
    Some(out)
}
fn ls(lines: &[&str]) -> Option<Vec<String>> {
    let mut out = vec![];
    let total = re!(r"^total [0-9]{1,12}[KMGTPE]?$").is_match(lines[0]);
    if total {
        out.push(lines[0].to_owned())
    }
    let mut entries = vec![];
    let pattern = re!(
        r"^ *([-bcdlps][-rwxsStT]{9}[.+@]?) +[0-9]{1,10} +([^ ]+) +([^ ]+) +([0-9]{1,15}(?:\.[0-9])?[KMGTPE]?) +(?:[0-9]{4}-[0-9]{2}-[0-9]{2} +[0-9]{2}:[0-9]{2}|\p{L}{3,5}\.? +[0-9]{1,2} +(?:[0-9]{2}:[0-9]{2}|[0-9]{4})) (.+)$"
    );
    for line in &lines[usize::from(total)..] {
        entries.push(pattern.captures(line)?)
    }
    let first = entries.first()?;
    let uniform = entries.iter().all(|e| e[2] == first[2] && e[3] == first[3]);
    if uniform {
        out.push(format!("owner:group {}:{}", &first[2], &first[3]))
    }
    for e in entries {
        out.push(if uniform {
            format!("{} {} {}", &e[1], &e[4], &e[5])
        } else {
            format!("{} {}:{} {} {}", &e[1], &e[2], &e[3], &e[4], &e[5])
        });
    }
    Some(out)
}
fn tree_entry(mut line: &str) -> Option<(usize, &str)> {
    for depth in 0.. {
        let end = line.char_indices().nth(4)?.0;
        let unit = line[..end].replace('\u{a0}', " ");
        line = &line[end..];
        match unit.as_str() {
            "│   " | "    " | "|   " => continue,
            "├── " | "└── " | "|-- " | "`-- "
                if !line.contains('/') && line.trim_start() == line =>
            {
                return Some((depth, line));
            }
            _ => return None,
        }
    }
    None
}
// Input is already depth-first. A deeper next node marks the preceding
// entry as a directory, so a recursive tree is unnecessary.
fn tree(lines: &[&str], require_footer: bool) -> Option<Vec<String>> {
    if lines.len() < 2 || lines[0].is_empty() {
        return None;
    }
    let mut out = vec![lines[0].to_owned()];
    let mut next_depth = 0;
    for (i, line) in lines.iter().enumerate().skip(1) {
        if line.is_empty() {
            if lines.len() != i + 2 || i == 1 {
                return None;
            }
            let footer = lines[i + 1];
            let m =
                re!(r"^([0-9]{1,9}) directories?(?:, ([0-9]{1,9}) files?)?$").captures(footer)?;
            let n = m[1].parse::<usize>().ok()?
                + m.get(2).map_or(0, |v| v.as_str().parse().unwrap_or(0));
            if n != i - 1 {
                return None;
            }
            out.push(footer.to_owned());
            return Some(out);
        }
        let (depth, name) = tree_entry(line)?;
        if depth > next_depth {
            return None;
        }
        if depth == next_depth && depth > 0 {
            out.last_mut()?.push('/')
        }
        next_depth = depth + 1;
        out.push(format!("{}{name}", "  ".repeat(next_depth)));
    }
    (!require_footer).then_some(out)
}
pub(super) fn tree_signature(text: &str) -> bool {
    text.split('\n')
        .nth(1)
        .and_then(tree_entry)
        .is_some_and(|(d, _)| d == 0)
        && lines(text).and_then(|v| tree(&v, true)).is_some()
}
impl Kind {
    pub(super) fn render(self, text: &str) -> (&'static str, Option<String>) {
        let name = match self {
            Self::Ls => "ls-long",
            Self::Tree => "tree",
            Self::Find => "find-paths",
            Self::Native => "path-list",
        };
        let out = lines(text)
            .and_then(|v| match self {
                Self::Ls => ls(&v),
                Self::Tree => tree(&v, false),
                Self::Find => paths(&v, false),
                Self::Native => paths(&v, true),
            })
            .map(|v| v.join("\n") + if text.ends_with('\n') { "\n" } else { "" });
        (name, out)
    }
}
