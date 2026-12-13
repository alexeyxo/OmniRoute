use super::*;

pub(super) fn status_command(command: &str) -> Option<bool> {
    if !re!(r"(?i)^git\s+status\b").is_match(command) {
        return None;
    }
    let mut v1 = false;
    for arg in command.split_whitespace().skip(2) {
        if matches!(arg, "--" | "|") {
            break;
        }
        if arg.starts_with("--") {
            if matches!(arg, "--porcelain=v2" | "--porcelain=2") {
                return Some(true);
            }
            v1 |= matches!(arg.split('=').next(), Some("--short" | "--porcelain"));
        } else if let Some(flags) = arg.strip_prefix('-') {
            if flags.contains('z') {
                return Some(true);
            }
            v1 |= flags.contains('s');
        }
    }
    v1.then_some(false)
}
fn entry(line: &str) -> Option<(&str, &str)> {
    let code = line.get(..2)?;
    let path = line.get(2..)?.strip_prefix(' ')?;
    if path.is_empty()
        || code == "  "
        || !matches!(code, "??" | "!!") && !code.bytes().all(|b| b" MTADRCU".contains(&b))
    {
        return None;
    }
    if code.contains(['R', 'C']) {
        let (a, b) = path.split_once(" -> ")?;
        if a.is_empty() || b.is_empty() || b.contains(" -> ") {
            return None;
        }
    }
    Some((code, path))
}
pub(super) fn porcelain(line: &str) -> bool {
    line.starts_with("## ") && line.len() > 3 || entry(line).is_some()
}
fn directories(out: &mut Vec<String>, paths: &[String]) {
    let mut dirs = vec![];
    let mut loose = vec![];
    let mut groups = HashMap::new();
    for path in paths {
        if let Some(i) = path.rfind('/')
            && !path.starts_with('"')
        {
            let (dir, name) = path.split_at(i + 1);
            groups
                .entry(dir)
                .or_insert_with(|| {
                    dirs.push(dir);
                    vec![]
                })
                .push(name)
        } else {
            loose.push(path)
        }
    }
    for dir in dirs {
        let names = &groups[dir];
        if names.len() <= 3 {
            out.extend(names.iter().map(|name| format!("  {dir}{name}")))
        } else {
            out.push(format!(
                "  {dir} ({}): {} (+{} more)",
                names.len(),
                names[..3].join(" "),
                names.len() - 3
            ))
        }
    }
    out.extend(loose.into_iter().map(|p| format!("  {p}")));
}
pub(super) fn status(text: &str) -> Option<String> {
    if text.contains('\0') {
        return None;
    }
    let mut lines = text.split_terminator('\n').map(bare).peekable();
    let mut out = vec![];
    if let Some(branch) = lines.next_if(|s| s.starts_with("## ")) {
        if branch.len() <= 3 {
            return None;
        }
        out.push(branch.to_string());
    }
    lines.peek()?;
    let mut groups: [Vec<String>; 5] = Default::default();
    for line in lines {
        let (code, path) = entry(line)?;
        match code {
            "??" => groups[3].push(path.to_string()),
            "!!" => groups[4].push(path.to_string()),
            "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => groups[2].push(line.to_string()),
            _ => {
                for (i, c) in code.chars().enumerate() {
                    if c != ' ' {
                        groups[i].push(format!("{c} {path}"))
                    }
                }
            }
        }
    }
    for (i, label) in ["staged", "unstaged", "unmerged", "untracked", "ignored"]
        .iter()
        .enumerate()
    {
        let paths = &groups[i];
        if paths.is_empty() {
            continue;
        }
        out.push(format!("{label}: {}", paths.len()));
        if i >= 3 {
            directories(&mut out, paths)
        } else {
            out.extend(paths.iter().map(|p| format!("  {p}")))
        }
    }
    Some(out.join("\n"))
}

fn word_diff(cmd: &str) -> bool {
    cmd.split_whitespace().take(128).any(|word| {
        let (name, value) = word.split_once('=').unwrap_or((word, ""));
        (name.len() >= 8 && "--word-diff".starts_with(name) && value != "none")
            || (name.len() >= "--word-diff-r".len() && "--word-diff-regex".starts_with(name))
            || (name.len() >= "--color-w".len() && "--color-words".starts_with(name))
    })
}
fn complete(kinds: &HashSet<&str>) -> bool {
    let mut valid = kinds.contains("new file mode") || kinds.contains("deleted file mode");
    for (a, b) in [
        ("old mode", "new mode"),
        ("rename from", "rename to"),
        ("copy from", "copy to"),
    ] {
        if kinds.contains(a) != kinds.contains(b) {
            return false;
        }
        valid |= kinds.contains(a);
    }
    valid
}
type Lines<'a> = std::iter::Peekable<std::str::SplitTerminator<'a, char>>;
#[derive(Default)]
struct Hunks {
    body: Vec<String>,
    adds: usize,
    dels: usize,
}
impl Hunks {
    fn read(&mut self, lines: &mut Lines) -> Option<()> {
        let header = lines.next()?;
        let c =
            re!(r"^@@ -[0-9]{1,9}(?:,([0-9]{1,9}))? \+[0-9]{1,9}(?:,([0-9]{1,9}))? @@(?: .*)?$")
                .captures(bare(header))?;
        let count = |i| c.get(i).map_or(Some(1usize), |m| m.as_str().parse().ok());
        let (mut old, mut new) = (count(1)?, count(2)?);
        self.body.push(header.to_string());
        let mut changed = false;
        let mut after_change = false;
        if lines.peek()?.starts_with('\\') {
            return None;
        }
        while old > 0 || new > 0 || lines.peek().is_some_and(|l| l.starts_with('\\')) {
            let line = lines.next()?;
            let s = bare(line);
            if s == r"\ No newline at end of file" {
                if after_change {
                    self.body.push(line.to_string())
                }
                continue;
            }
            let tag = s.bytes().next().unwrap_or(b' ');
            if s.get(1..)
                .is_some_and(|v| v.starts_with("<<<<<<<") || v.starts_with(">>>>>>>"))
            {
                return None;
            }
            match tag {
                b' ' => {
                    old = old.checked_sub(1)?;
                    new = new.checked_sub(1)?;
                    after_change = false;
                    continue;
                }
                b'-' => {
                    old = old.checked_sub(1)?;
                    self.dels += 1;
                }
                b'+' => {
                    new = new.checked_sub(1)?;
                    self.adds += 1;
                }
                _ => return None,
            }
            changed = true;
            after_change = true;
            self.body.push(line.to_string());
        }
        changed.then_some(())
    }
}
pub(super) fn diff(text: &str, cmd: &str) -> Option<String> {
    if word_diff(cmd) {
        return None;
    }
    let mut lines = text.split_terminator('\n').peekable();
    let mut out = vec![];
    while let Some(header) = lines.next() {
        if !header.starts_with("diff --git ") {
            return None;
        }
        out.push(header.to_string());
        let mut kinds = HashSet::new();
        let index = re!(r"^index [0-9a-f]{4,64}\.\.[0-9a-f]{4,64}(?: [0-7]{6})?$");
        let metadata = re!(
            r"^(old mode|new mode|deleted file mode|new file mode|copy from|copy to|rename from|rename to|similarity index|dissimilarity index) \S"
        );
        while let Some(&raw) = lines.peek() {
            let line = bare(raw);
            if index.is_match(line) {
                lines.next();
            } else if let Some(m) = metadata.captures(line) {
                kinds.insert(m.get(1)?.as_str());
                out.push(lines.next()?.to_owned());
            } else {
                break;
            }
        }
        let paths = lines.next_if(|l| l.starts_with("--- "));
        if let Some(old) = paths {
            let new = lines.next()?;
            let from = &bare(old)[4..];
            let to = bare(new).strip_prefix("+++ ")?;
            if !from.starts_with("a/")
                || !to.starts_with("b/")
                || bare(header) != format!("diff --git {from} {to}")
            {
                out.extend([old.to_owned(), new.to_owned()]);
            }
        }
        let mut hunks = Hunks::default();
        while lines.peek().is_some_and(|l| l.starts_with("@@")) {
            hunks.read(&mut lines)?
        }
        if hunks.body.is_empty() {
            if paths.is_some() || !complete(&kinds) {
                return None;
            }
        } else {
            out.push(format!("# +{} -{}", hunks.adds, hunks.dels));
            out.extend(hunks.body);
        }
    }
    (!out.is_empty()).then(|| out.join("\n"))
}
