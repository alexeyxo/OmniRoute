// Selection uses the same scope identifiers and cursor as the dashboard.
use super::*;
use rand::Rng;

fn key(prefix: &str, text: &str) -> Option<String> {
    if text.encode_utf16().take(4097).count() > 4096 {
        return None;
    }
    let s = text.trim();
    if s.is_empty() {
        return None;
    }
    Some(
        if s.len() <= 180
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        {
            format!("{prefix}:{s}")
        } else {
            format!("{prefix}:sha256:{}", keys::secret::fingerprint(s))
        },
    )
}
pub(crate) fn header_key(headers: &axum::http::HeaderMap) -> Option<String> {
    [
        "x-codex-session-id",
        "x-session-id",
        "x-omniroute-session",
        "x-claude-code-session-id",
        "x-omniroute-session-id",
    ]
    .iter()
    .find_map(|h| {
        headers
            .get(*h)?
            .to_str()
            .ok()
            .and_then(|v| key("header", v))
    })
}
fn text(v: &Value) -> Option<String> {
    let mut out = Vec::new();
    let parts = v
        .as_array()
        .or_else(|| v["parts"].as_array())
        .map_or(std::slice::from_ref(v), Vec::as_slice);
    for part in parts {
        if out.len() >= 4095 {
            break;
        }
        let Some(s) = part
            .as_str()
            .or_else(|| part["text"].as_str())
            .or_else(|| part["content"].as_str())
            .or_else(|| part["prompt"].as_str())
        else {
            continue;
        };
        let prefix = usize::from(!out.is_empty());
        let chunk = s
            .encode_utf16()
            .take(4096 - out.len() - prefix)
            .collect::<Vec<_>>();
        if String::from_utf16_lossy(&chunk).trim().is_empty() {
            continue;
        }
        if prefix > 0 {
            out.push(10)
        }
        out.extend(chunk);
    }
    (!out.is_empty()).then(|| String::from_utf16_lossy(&out))
}
pub(crate) fn body_key(v: &Value) -> Option<String> {
    for (name, value) in [
        ("metadata", &v["metadata"]["session_id"]),
        ("metadata", &v["metadata"]["sessionId"]),
        ("conversation", &v["conversation_id"]),
        ("session", &v["session_id"]),
        ("prompt-cache", &v["prompt_cache_key"]),
    ] {
        if let Some(k) = value.as_str().and_then(|s| key(name, s)) {
            return Some(k);
        }
    }
    let message = |field: &str, content: &str| {
        let items = v[field].as_array()?;
        let first = items
            .iter()
            .find(|m| m["role"] == "user")
            .or_else(|| items.first())?;
        text(first.get(content).unwrap_or(first))
    };
    let input = &v["input"];
    let first = input
        .as_array()
        .and_then(|a| a.iter().find_map(|m| text(m.get("content").unwrap_or(m))))
        .or_else(|| text(input))
        .or_else(|| message("messages", "content"))
        .or_else(|| message("contents", "parts"))
        .or_else(|| {
            ["prompt", "query", "instruction"]
                .iter()
                .find_map(|k| text(&v[*k]))
        })?;
    Some(format!(
        "input:sha256:{}",
        keys::secret::fingerprint(&first)
    ))
}
// cyrb53 over JS UTF-16 code units. The same session stays on the same
// member across the TypeScript and Rust runtimes, independent of list order.
fn score(session: &str, id: &str) -> u64 {
    let (mut x, mut y) = (0xdeadbeefu32, 0x41c6ce57u32);
    for c in session.encode_utf16().chain([0]).chain(id.encode_utf16()) {
        x = (x ^ u32::from(c)).wrapping_mul(2654435761);
        y = (y ^ u32::from(c)).wrapping_mul(1597334677);
    }
    let mix = |a: u32, b: u32| {
        (a ^ (a >> 16)).wrapping_mul(2246822507) ^ (b ^ (b >> 13)).wrapping_mul(3266489909)
    };
    x = mix(x, y);
    y = mix(y, x);
    (u64::from(y & 2097151) << 32) | u64::from(x)
}
fn fastest(db: &Connection, members: &[Value]) -> Result<usize> {
    let hours = env::var("PROXY_LATENCY_WINDOW_HOURS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(3);
    let mut latency = BTreeMap::new();
    let mut stmt = db.prepare(
        "SELECT proxy_host,proxy_port,avg(latency_ms) FROM proxy_logs
        WHERE unixepoch(timestamp)>=unixepoch()-?*3600 AND coalesce(attempt_issue,'')<>'abandoned'
        AND proxy_host IS NOT NULL AND proxy_port IS NOT NULL GROUP BY proxy_host,proxy_port",
    )?;
    for row in stmt.query_map([hours], |r| {
        Ok((
            (r.get::<_, String>(0)?, r.get::<_, i64>(1)?),
            r.get::<_, Option<f64>>(2)?.unwrap_or_default(),
        ))
    })? {
        let (pair, ms) = row?;
        latency.insert(pair, ms);
    }
    let cost = |m: &Value| {
        latency
            .get(&(
                m["host"].as_str().unwrap_or_default().to_string(),
                m["port"].as_i64().unwrap_or_default(),
            ))
            .copied()
            .unwrap_or(-1.)
    };
    Ok((0..members.len())
        .min_by(|&a, &b| cost(&members[a]).total_cmp(&cost(&members[b])))
        .unwrap())
}
pub(super) fn select(
    db: &Connection,
    members: &[Value],
    session: Option<&str>,
    advance: bool,
) -> Result<usize> {
    if members.len() == 1 {
        return Ok(0);
    }
    let scope = members[0]["level"].as_str().unwrap();
    let id = if scope == "global" {
        "__global__"
    } else {
        members[0]["scopeId"].as_str().unwrap_or_default()
    };
    let (strategy,cursor,expired)=db.query_row("SELECT strategy,cursor,coalesce(unixepoch(rotated_at)+sticky_window_minutes*60<=unixepoch(),1) FROM proxy_scope_rotation WHERE scope=? AND scope_id=?",params![scope,id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,bool>(2)?))).optional()?.unwrap_or(("round-robin".into(),0,true));
    let index = cursor.rem_euclid(members.len() as i64) as usize;
    match strategy.as_str() {
        "session" if session.is_some() => Ok((0..members.len())
            .max_by_key(|&i| {
                (
                    score(session.unwrap(), members[i]["id"].as_str().unwrap()),
                    std::cmp::Reverse(i),
                )
            })
            .unwrap()),
        "random" => Ok(rand::rng().random_range(0..members.len())),
        "latency" => fastest(db, members),
        "sticky" if !expired => Ok(index),
        _ => {
            let sticky = strategy == "sticky";
            if advance {
                db.execute("INSERT INTO proxy_scope_rotation(scope,scope_id,strategy,cursor,updated_at) VALUES(?1,?2,'round-robin',1,?3)
                ON CONFLICT(scope,scope_id) DO UPDATE SET cursor=?4, updated_at=?3, rotated_at=CASE WHEN strategy='sticky' THEN ?3 ELSE rotated_at END",
                    params![scope,id,chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),cursor.checked_add(1).unwrap_or(0)])?;
            }
            Ok((index + usize::from(sticky)) % members.len())
        }
    }
}
