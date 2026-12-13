// Management retrieval has no principal parameter. Only the anonymous CCR
// namespace belongs here, even if a caller supplies a principal in the body.
use super::*;
use fancy_regex::{Expr, RegexBuilder};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

struct Block {
    content: Arc<str>,
    expires: i64,
    accessed: Instant,
}
#[derive(Default)]
pub(crate) struct Blocks(Mutex<HashMap<String, Block>>);
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 5000;
impl Blocks {
    fn read(&self, db: &Connection, hash: &str) -> Option<Arc<str>> {
        let now = chrono::Utc::now().timestamp_millis();
        {
            let mut blocks = self.0.lock().ok()?;
            if let Some(hit) = blocks.get_mut(hash) {
                if hit.expires > now {
                    hit.accessed = Instant::now();
                    return Some(hit.content.clone());
                }
                blocks.remove(hash);
            }
        }
        if std::env::var("COMPRESSION_CCR_DURABLE_STORE").as_deref() == Ok("false") {
            return None;
        }
        let (content,expires):(String,i64)=db.query_row(
            "SELECT content,expires_at FROM ccr_blocks WHERE principal_id='__anon__' AND hash=?1",
            [hash],|row|Ok((row.get(0)?,row.get(1)?))
        ).ok()?;
        if expires <= now {
            let _=db.execute("DELETE FROM ccr_blocks WHERE principal_id='__anon__' AND hash=?1 AND expires_at<=?2",params![hash,now]);
            return None;
        }
        let _ = db.execute(
            "UPDATE ccr_blocks SET last_accessed_at=?2 WHERE principal_id='__anon__' AND hash=?1",
            params![hash, now],
        );
        let content: Arc<str> = content.into();
        if content.len() <= CACHE_BYTES
            && let Ok(mut blocks) = self.0.lock()
        {
            blocks.retain(|_, v| v.expires > now);
            let mut bytes = blocks.values().map(|v| v.content.len()).sum::<usize>();
            while (blocks.len() >= MAX_ENTRIES || bytes + content.len() > CACHE_BYTES)
                && let Some(key) = blocks
                    .iter()
                    .min_by_key(|(_, b)| b.accessed)
                    .map(|(k, _)| k.clone())
            {
                if let Some(prior) = blocks.remove(&key) {
                    bytes -= prior.content.len();
                }
            }
            blocks.insert(
                hash.to_owned(),
                Block {
                    content: content.clone(),
                    expires,
                    accessed: Instant::now(),
                },
            );
        }
        Some(content)
    }
}
type Output = std::result::Result<String, &'static str>;
const UNSAFE: &str = "pattern rejected: potentially catastrophic backtracking";
const TIMEOUT: &str = "grep exceeded its 1000 ms time budget; use a narrower pattern";

// Inspect parsed operators, so escaped characters and character classes
// aren't counted as repetition. Keep the same limits as the JS query path.
#[derive(Default)]
struct Repetitions {
    total: usize,
    unbounded: usize,
}
impl Repetitions {
    fn check(&mut self, expr: &Expr, nested: bool) -> std::result::Result<(), &'static str> {
        match expr {
            Expr::Repeat { child, hi, .. } => {
                self.total += 1;
                self.unbounded += usize::from(*hi == usize::MAX);
                if nested || self.total > 25 {
                    return Err(UNSAFE);
                }
                self.check(child, true)?;
            }
            Expr::Group(child) | Expr::LookAround(child, _) => self.check(child, nested)?,
            Expr::Concat(parts) | Expr::Alt(parts) => {
                for part in parts {
                    self.check(part, nested)?
                }
            }
            Expr::Empty
            | Expr::Any { .. }
            | Expr::Assertion(_)
            | Expr::Literal { .. }
            | Expr::Delegate { .. }
            | Expr::Backref { .. } => {}
            _ => return Err(UNSAFE),
        }
        Ok(())
    }
}
fn grep(content: &str, body: &Value) -> Output {
    let pattern = body["pattern"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or("grep requires a 'pattern'")?;
    // The query engine has its own JS String.length limit after schema validation.
    if pattern.encode_utf16().count() > 512 {
        return Err("pattern exceeds 512 chars");
    }
    let mut repeats = Repetitions::default();
    repeats.check(&Expr::parse_tree(pattern).map_err(|_| UNSAFE)?.expr, false)?;
    if repeats.unbounded > 1 {
        return Err("pattern rejected: at most one unbounded quantifier (*, +, {n,}) is allowed");
    }
    let re = RegexBuilder::new(pattern)
        .backtrack_limit(100_000)
        .delegate_size_limit(1024 * 1024)
        .build()
        .map_err(|_| "invalid regex pattern")?;
    let start = Instant::now();
    let mut matches = vec![];
    let mut unique = HashSet::new();
    let mut count = 0;
    for line in content.split('\n') {
        if start.elapsed() > Duration::from_secs(1) {
            return Err(TIMEOUT);
        }
        if !re.is_match(line).map_err(|_| TIMEOUT)? {
            continue;
        }
        if body["unique"] != true || unique.insert(line) {
            matches.push(line)
        }
        count += 1;
        if count == 1000 {
            matches.push("…[truncated at 1000 matches]");
            break;
        }
    }
    Ok(matches.join("\n"))
}
fn query(content: &str, body: &Value) -> Output {
    let mode = body["mode"].as_str().unwrap_or("full");
    if mode == "full" {
        return Ok(content.into());
    }
    if mode == "grep" {
        return grep(content, body);
    }
    let number = |name: &str| body[name].as_f64().map(|n| n as usize);
    let lines: Vec<_> = content.split('\n').collect();
    let len = lines.len();
    match mode {
        "stats" => Ok(format!(
            r#"{{"lines":{len},"chars":{},"bytes":{}}}"#,
            content.encode_utf16().count(),
            content.len()
        )),
        "head" => {
            let n = number("n").ok_or("head requires a positive 'n'")?;
            Ok(lines[..n.min(len)].join("\n"))
        }
        "tail" => {
            let n = number("n").ok_or("tail requires a positive 'n'")?;
            Ok(lines[len.saturating_sub(n)..].join("\n"))
        }
        "lines" => {
            let (Some(start), Some(end)) = (number("start"), number("end")) else {
                return Err("lines requires positive 'start' and 'end' (1-indexed)");
            };
            if start > end {
                return Err("lines: 'start' must be <= 'end'");
            }
            Ok(lines[(start - 1).min(len)..end.min(len)].join("\n"))
        }
        _ => unreachable!("validated CCR mode"),
    }
}
pub(super) async fn post(State(app): State<App>, bytes: Bytes) -> Response {
    let Some(server) = &app.server else {
        return unsupported();
    };
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return fail(StatusCode::BAD_REQUEST, "Invalid JSON body");
    };
    let issues = rtk::issues(&CATALOG["schemas"]["retrieve"], &body);
    if issues.as_array().is_some_and(|v| !v.is_empty()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Invalid request","details":issues})),
        )
            .into_response();
    }
    let hash = body["hash"].as_str().unwrap_or_default().to_owned();
    let blocks = server.ccr.clone();
    let Ok(Some(block)) = app.store.run(move |db| Ok(blocks.read(db, &hash))).await else {
        return Json(json!({"found":false})).into_response();
    };
    match tokio::task::spawn_blocking(move || query(&block, &body)).await {
        Ok(Ok(text)) => Json(json!({"found":true,"block":text})).into_response(),
        Ok(Err(error)) => Json(json!({"found":true,"error":error})).into_response(),
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "Retrieve failed"),
    }
}
