use super::*;
use regex::Regex;
use std::{
    fs,
    io::Write,
    path::Path,
    sync::atomic::{AtomicI64, Ordering},
};

fn redact(s: &str) -> (String, bool) {
    static PATTERNS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
        (r"(?-u:\bsk-[A-Za-z0-9_-]{16,}\b)","[REDACTED_OPENAI_KEY]"),
        (r"(?-u:\bxox[baprs]-[A-Za-z0-9-]{16,}\b)","[REDACTED_SLACK_TOKEN]"),
        (r"(?-u:\bAKIA[0-9A-Z]{16}\b)","[REDACTED_AWS_KEY]"),
        (r#"(?i)((?:api[_-]?key|api[_-]?token|access[_-]?key|access[_-]?token|client[_-]?secret|auth[_-]?token|private[_-]?key|secret[_-]?key|credentials?|token|secret|password)\s*[:=]\s*)("[^"]+"|'[^']+'|\S+)"#,"${1}[REDACTED]"),
        (r"(?i)((?:Proxy-)?Authorization:\s*(?:Bearer|Basic)\s+)[A-Za-z0-9._~+/-]+=*","${1}[REDACTED]"),
    ].into_iter().map(|(p,r)|(Regex::new(p).unwrap(),r)).collect()
    });
    let mut text = s.to_owned();
    let mut changed = false;
    for (re, replacement) in PATTERNS.iter() {
        if let std::borrow::Cow::Owned(v) = re.replace_all(&text, *replacement) {
            text = v;
            changed = true;
        }
    }
    (text, changed)
}
fn dir(path: &Path) -> bool {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let _ = builder.create(path);
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}
fn write(path: &Path, bytes: &[u8]) -> Option<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).ok()?;
    if file.write_all(bytes).is_err() {
        let _ = fs::remove_file(path);
        return None;
    }
    Some(())
}
fn purge(root: &Path, now: i64, config: &Value) {
    static LAST: AtomicI64 = AtomicI64::new(0);
    if LAST
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            (now - last >= 60000).then_some(now)
        })
        .is_err()
    {
        return;
    }
    let max = config["rawOutputMaxFiles"].as_u64().unwrap_or(100000) as usize;
    let age = config["rawOutputMaxAgeDays"].as_i64().unwrap_or(30) * 86_400_000;
    let mut files = samples::files(root);
    files.sort_by_cached_key(|(name, _)| {
        std::cmp::Reverse(
            name.split('-')
                .next()
                .and_then(|n| n.parse::<i64>().ok())
                .unwrap_or_default(),
        )
    });
    let mut kept = 0;
    for (name, path) in files {
        let Some(ts) = name
            .split('-')
            .next()
            .and_then(|n| n.parse::<i64>().ok())
            .filter(|n| *n > 0)
        else {
            continue;
        };
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        if now - ts <= age && kept < max {
            kept += 1;
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            let _ = fs::remove_file(path.with_extension("meta.json"));
        }
    }
}
pub(super) fn store(
    data: &Path,
    config: &Value,
    raw: &str,
    command: Option<&str>,
) -> Option<Value> {
    static FAILURE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"(?i)(?-u:\b)({})(?-u:\b)",
            string(&RTK["severity"])
        ))
        .unwrap()
    });
    static NONWORD: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^A-Za-z0-9_-]+").unwrap());
    let failure = FAILURE.is_match(raw);
    if raw.trim().is_empty()
        || !(config["rawOutputRetention"] == "always"
            || config["rawOutputRetention"] == "failures" && failure)
    {
        return None;
    }
    let max = config["rawOutputMaxBytes"].as_u64().unwrap_or(1048576) as usize;
    let (mut text, redacted) = redact(&raw[..raw.floor_char_boundary(max.min(raw.len()))]);
    if raw.len() > max {
        text.push_str(&format!("\n\n--- truncated at {max} bytes ---"))
    }
    let now = chrono::Utc::now().timestamp_millis();
    // A command can also contain private fields. Keep them out of both
    // the filename and the metadata used by the learning endpoint.
    let command = command.map(|c| redact(c).0);
    let normalized = NONWORD.replace_all(command.as_deref().unwrap_or("tool-output"), "_");
    let slug = normalized.trim_matches('_');
    let slug = &slug[..slug.len().min(48)];
    let hash = digest(&format!(
        "{now}:{slug}:{}:{text}",
        raw.encode_utf16().count()
    ));
    let id = &hash[..24];
    let root = data.join("rtk");
    let store = root.join("raw-output");
    let bucket = store.join(&id[..2]);
    if !dir(&root) || !dir(&store) || !dir(&bucket) {
        return None;
    }
    let slug = if slug.is_empty() { "tool-output" } else { slug };
    let path = bucket.join(format!("{now}-{slug}-{id}.log"));
    write(&path, text.as_bytes())?;
    let meta = json!({"command":command,"timestamp":now,"failure":failure,"redacted":redacted,"bytes":text.len()});
    let _ = write(
        &path.with_extension("meta.json"),
        meta.to_string().as_bytes(),
    );
    purge(&store, now, config);
    Some(json!({"id":id,"path":path,"bytes":text.len(),"sha256":digest(&text),"redacted":redacted}))
}
