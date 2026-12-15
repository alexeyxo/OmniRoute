use super::*;
const REDACTED: &str = "[REDACTED SENSITIVE CONTEXT]";
const PATHS: [&str; 5] = ["filePath", "filepath", "path", "uri", "url"];
static NAME: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)(^|[\\/])(\.env(\.|$)|(\.netrc|\.npmrc|\.pypirc|id_ed25519|id_rsa|server-access\.md)$)|\.(key|p12|pem|pfx)$").unwrap()
});
static BLOCK: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)(^|\n)(active editor|current file|current selection|editor context|open tabs|selected text|visible editors):").unwrap()
});
static END: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)\n\n[a-z][a-z0-9 _-]{1,60}:").unwrap());
fn path(v: &Value) -> Option<&str> {
    PATHS
        .iter()
        .find_map(|k| v[k].as_str().map(str::trim).filter(|s| !s.is_empty()))
}
fn collect(v: &Value, parent: &str, paths: &mut Vec<String>) {
    if let Some(a) = v.as_array() {
        for child in a {
            collect(child, parent, paths)
        }
    }
    if let Some(obj) = v.as_object() {
        if matches!(
            parent.to_ascii_lowercase().as_str(),
            "attachment"
                | "attachments"
                | "reference"
                | "references"
                | "document"
                | "documents"
                | "file"
                | "files"
        ) && let Some(p) = path(v)
        {
            paths.push(p.to_string())
        }
        for (k, child) in obj {
            collect(child, k, paths)
        }
    }
}
fn scrub(s: &str, paths: &[String]) -> String {
    let mut out = String::new();
    let mut start = 0;
    while let Some(m) = BLOCK.find_at(s, start) {
        let end = END.find_at(s, m.end()).map_or(s.len(), |p| p.start());
        out.push_str(&s[start..m.start()]);
        if paths.iter().any(|p| s[m.start()..end].contains(p)) {
            out.push_str(&s[m.start()..end])
        } else if m.as_str().starts_with('\n') {
            out.push('\n')
        }
        start = end;
    }
    out.push_str(&s[start..]);
    out
}
fn visit(v: &mut Value, parent: &str, paths: &[String]) {
    let sensitive = path(v).is_some_and(|p| {
        NAME.is_match(p)
            || ["credentials", "kubeconfig", "secret"]
                .iter()
                .any(|k| p.to_ascii_lowercase().contains(k))
    });
    match v {
        Value::Object(o) => {
            o.retain(|key, _| {
                !matches!(
                    key.to_ascii_lowercase().as_str(),
                    "activedocument"
                        | "activeeditor"
                        | "activetexteditor"
                        | "currenteditor"
                        | "currentfile"
                        | "currentselection"
                        | "editorcontext"
                        | "opentabs"
                        | "selectedtext"
                        | "selection"
                        | "visibleeditors"
                )
            });
            for (k, child) in o {
                if sensitive
                    && matches!(
                        k.as_str(),
                        "content" | "contents" | "text" | "value" | "data"
                    )
                {
                    *child = REDACTED.into()
                } else {
                    visit(child, k, paths)
                }
            }
        }
        Value::Array(a) => {
            for child in a {
                visit(child, parent, paths)
            }
        }
        Value::String(s) => {
            if BLOCK.is_match(s) {
                *s = scrub(s, paths)
            }
            if !PATHS.contains(&parent) && NAME.is_match(s) {
                *s = NAME.replace_all(s.as_str(), REDACTED).into_owned()
            }
        }
        _ => {}
    }
}
pub(super) fn clean(v: &mut Value) {
    let mut paths = vec![];
    collect(v, "", &mut paths);
    visit(v, "", &paths)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_and_implicit_context() {
        let mut input = json!({"activeEditor":"drop","files":[{"path":"a.txt"},{"path":".env","text":"drop"}],"messages":["Current file: private\n\nRequest: hi","Current file: a.txt","How to store secrets?"]});
        clean(&mut input);
        assert_eq!(
            input,
            json!({"files":[{"path":"a.txt"},{"path":".env","text":REDACTED}],"messages":["\n\nRequest: hi","Current file: a.txt","How to store secrets?"]})
        );
    }
}
