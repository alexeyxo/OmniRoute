use super::*;
use fancy_regex::{Expr, RegexBuilder};
use std::time::{Duration, Instant};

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
pub(super) fn query(content: &str, body: &Value) -> Output {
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
    let Ok(Some(block)) = app
        .store
        .run(move |db| Ok(blocks.management(db, &hash)))
        .await
    else {
        return Json(json!({"found":false})).into_response();
    };
    match tokio::task::spawn_blocking(move || query(&block, &body)).await {
        Ok(Ok(text)) => Json(json!({"found":true,"block":text})).into_response(),
        Ok(Err(error)) => Json(json!({"found":true,"error":error})).into_response(),
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "Retrieve failed"),
    }
}
