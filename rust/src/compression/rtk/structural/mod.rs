use super::*;
use std::collections::HashMap;

// These are fixed format grammars. Operator-provided patterns use the
// bounded filter engine instead.
macro_rules! re {
    ($pattern:literal) => {{
        static RE: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new($pattern).expect("RTK format"));
        &*RE
    }};
}
mod git;
mod listings;
mod records;
mod tests;

pub(super) const FLAG: &str = "OMNIROUTE_RTK_STRUCTURAL_RENDERERS_ENABLED";
pub(super) fn may_run(cfg: &Value) -> bool {
    cfg["enableRenderers"] == true && cfg["applyToToolResults"] == true
}

fn bare(s: &str) -> &str {
    s.strip_suffix('\r').unwrap_or(s)
}
fn first(s: &str) -> &str {
    bare(s.split('\n').next().unwrap_or_default())
}

// The three inputs must stay distinct: a native tool such as Glob
// has no shell command, and ordinary messages are never reinterpreted.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Input<'a> {
    Other,
    Shell,
    Native(&'a str),
}
pub(super) enum Decision {
    Legacy,
    OverBudget,
    Preserve,
    Rendered(&'static str, String),
}

#[derive(Clone, Copy)]
enum Route {
    Diff,
    Status,
    Search,
    Json,
    Logs,
    Listing(listings::Kind),
    Test(tests::Runner),
}
impl Route {
    fn render(self, text: &str, cmd: &str) -> (&'static str, Option<String>) {
        match self {
            Self::Diff => ("unified-diff", git::diff(text, cmd)),
            Self::Status => ("git-status", git::status(text)),
            Self::Search => ("search-matches", records::search(text, cmd)),
            Self::Json => ("json-compact", records::compact(text)),
            Self::Logs => ("repeated-logs", records::logs(text)),
            Self::Listing(kind) => kind.render(text),
            Self::Test(runner) => ("test-summary", runner.render(text)),
        }
    }
}
fn route(text: &str, cmd: &str, input: Input, full: bool) -> Option<Route> {
    if let Input::Native(name) = input {
        return match name.trim().to_ascii_lowercase().as_str() {
            "grep" if records::search_start(text) => Some(Route::Search),
            "glob" | "glob_file_search" | "ls" | "list" | "list_dir" | "list_directory"
            | "listfiles" | "list_files" | "find_files" | "file_search" | "dir"
                if listings::looks_native(text) =>
            {
                Some(Route::Listing(listings::Kind::Native))
            }
            _ => None,
        };
    }
    if cmd.is_empty() {
        if re!(r"^diff --(?:git|cc|combined) ").is_match(text) {
            return Some(Route::Diff);
        }
        return (full && listings::tree_signature(text))
            .then_some(Route::Listing(listings::Kind::Tree));
    }
    if records::docker(cmd) {
        return Some(Route::Logs);
    }
    if re!(r"(?i)^git\s+(?:diff|show)\b").is_match(cmd) {
        return (!full || re!(r"(?m)^diff --(?:git|cc|combined) ").is_match(text))
            .then_some(Route::Diff);
    }
    if re!(r"(?i)^(?:rg|grep|ag)\b").is_match(cmd) {
        return (!full || records::search_start(text)).then_some(Route::Search);
    }
    if let Some(integral) = git::status_command(cmd) {
        return (integral || !full || git::porcelain(first(text))).then_some(Route::Status);
    }
    if let Some(runner) = tests::runner(cmd, text, full) {
        return Some(Route::Test(runner));
    }
    if records::json_command(cmd)
        && text
            .trim_start_matches([' ', '\r', '\n', '\t'])
            .starts_with(['{', '['])
    {
        return Some(Route::Json);
    }
    listings::command(cmd).map(Route::Listing)
}
fn within_budget(text: &str) -> bool {
    if text.len() > 512 * 1024 {
        return false;
    }
    !text
        .split_terminator('\n')
        .enumerate()
        .any(|(i, line)| i >= 8192 || line.len() > 16384)
}
pub(super) fn decide(
    text: &str,
    command: Option<&str>,
    input: Input,
    cfg: &Value,
    legacy: impl FnOnce() -> bool,
) -> Decision {
    if input == Input::Other {
        return Decision::Legacy;
    }
    let full = within_budget(text);
    let cmd = detect::last_segment(command.unwrap_or_default().trim());
    let Some(route) = route(text, cmd, input, full) else {
        return Decision::Legacy;
    };
    if !full {
        return Decision::OverBudget;
    }
    if input == Input::Shell && legacy() {
        return Decision::Legacy;
    }
    let (name, out) = route.render(text, cmd);
    let Some(out) = out else {
        return Decision::Preserve;
    };
    let chars = engine::int(&cfg["maxCharsPerResult"]);
    let lines = engine::max_lines(cfg, engine::int(&cfg["maxLinesPerResult"]));
    if (chars > 0 && out.encode_utf16().count() > chars)
        || out.split('\n').count() > lines
        || engine::tokens(&out) >= engine::tokens(text)
    {
        return Decision::Preserve;
    }
    Decision::Rendered(name, out)
}
