use super::*;
use axum::extract::Query;
use std::{
    fs,
    io::Read,
    path::{Path as FsPath, PathBuf},
};

type Params = Vec<(String, String)>;
const FLAT_GUARD: usize = 100_000;

// Never follow links out of the private RTK store, including sidecars.
fn read(path: &FsPath) -> Option<String> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut content = vec![];
    options.open(path).ok()?.read_to_end(&mut content).ok()?;
    Some(String::from_utf8_lossy(&content).into_owned())
}
fn names(dir: &FsPath) -> Vec<String> {
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return vec![];
    }
    let mut names: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}
fn find(dir: &FsPath, id: &str) -> Option<String> {
    for folder in [dir.join(&id[..2]), dir.to_owned()] {
        let entries = names(&folder);
        if folder == dir && entries.len() > FLAT_GUARD {
            break;
        }
        if let Some(name) = entries
            .iter()
            .find(|s| s.ends_with(".log") && s.contains(id))
            && let Some(content) = read(&folder.join(name))
        {
            return Some(content);
        }
    }
    None
}
fn store(app: &App) -> Option<PathBuf> {
    let root = app.server.as_ref()?.data.join("rtk");
    if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let dir = root.join("raw-output");
    fs::symlink_metadata(&dir).ok()?.is_dir().then_some(dir)
}

pub(in crate::compression) async fn raw(
    State(app): State<App>,
    Path(id): Path<String>,
) -> Response {
    if id.len() != 24
        || !id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Invalid raw output id"})),
        )
            .into_response();
    }
    let result = tokio::task::spawn_blocking(move || find(&store(&app)?, &id)).await;
    match result {
        Ok(Some(text)) => (
            [
                ("cache-control", "no-store"),
                ("content-type", "text/plain; charset=utf-8"),
            ],
            text,
        )
            .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"Raw output not found"})),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
pub(super) fn files(dir: &FsPath) -> Vec<(String, PathBuf)> {
    let mut files = vec![];
    let entries = names(dir);
    let flat = entries.len() <= FLAT_GUARD;
    for name in entries {
        if flat && name.ends_with(".log") {
            files.push((name.clone(), dir.join(&name)));
        } else if name.encode_utf16().count() == 2 {
            let bucket = dir.join(name);
            for name in names(&bucket).into_iter().filter(|s| s.ends_with(".log")) {
                files.push((name.clone(), bucket.join(name)));
            }
        }
    }
    files.sort_by(|a, b| b.0.encode_utf16().cmp(a.0.encode_utf16()));
    files
}
fn command(name: &str, path: &FsPath) -> String {
    if let Some(text) = read(&path.with_extension("meta.json"))
        && let Ok(meta) = serde_json::from_str::<Value>(&text)
        && let Some(command) = meta["command"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return command.to_owned();
    }
    static SLUG: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)^[0-9]+-|(?:-[0-9a-f]{24})?\.log$").unwrap());
    let slug = SLUG.replace_all(name, "");
    let command = slug
        .split('_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if command.trim().is_empty() {
        "tool-output".into()
    } else {
        command.trim().into()
    }
}
fn field<'a>(params: &'a Params, key: &str) -> &'a str {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map_or("", |(_, v)| v.trim())
}
fn limit(s: &str) -> usize {
    let n = match s.get(..2) {
        Some("0x" | "0X") => u64::from_str_radix(&s[2..], 16).ok().map(|n| n as f64),
        Some("0b" | "0B") => u64::from_str_radix(&s[2..], 2).ok().map(|n| n as f64),
        Some("0o" | "0O") => u64::from_str_radix(&s[2..], 8).ok().map(|n| n as f64),
        _ => s.parse::<f64>().ok(),
    };
    n.filter(|v| v.is_finite() && *v > 0.)
        .map_or(500, |v| (v as usize).clamp(1, 2000))
}
async fn analyze(app: App, limit: usize, target: Option<String>) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        let mut stats = suggestions::Stats::default();
        let id = target.as_deref().map(suggestions::command_id);
        let mut seen = 0;
        if let Some(dir) = store(&app) {
            for (name, path) in files(&dir) {
                let Some(output) = read(&path).filter(|s| !s.trim().is_empty()) else {
                    continue;
                };
                // The limit applies before matching a command, across all buckets.
                if id
                    .as_ref()
                    .is_none_or(|id| suggestions::command_id(&command(&name, &path)) == *id)
                {
                    stats.observe(&output, target.is_some());
                }
                seen += 1;
                if seen == limit {
                    break;
                }
            }
        }
        stats.report(target.as_deref())
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
pub(in crate::compression) async fn discover(
    State(app): State<App>,
    Query(params): Query<Params>,
) -> Response {
    analyze(app, limit(field(&params, "limit")), None).await
}
pub(in crate::compression) async fn learn(
    State(app): State<App>,
    Query(params): Query<Params>,
) -> Response {
    let cmd = field(&params, "command");
    if cmd.is_empty() {
        return (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"The 'command' query parameter is required.","type":"invalid_request"}}))).into_response();
    }
    analyze(app, limit(field(&params, "limit")), Some(cmd.to_owned())).await
}
