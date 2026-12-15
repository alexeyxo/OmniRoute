use super::*;
fn tokens(s: &str) -> usize {
    s.encode_utf16().count().div_ceil(4)
}
fn summarize(db: &Connection, i: &Input) -> Result<Response> {
    let days =
        i.v.get("olderThanDays")
            .map_or(30, |v| v.as_i64().unwrap_or_default());
    let owner = i.v["apiKeyId"].as_str();
    if !(1..=365).contains(&days)
        || i.v.get("dryRun").is_some_and(|v| !v.is_boolean())
        || i.v.get("apiKeyId").is_some_and(|x| !x.is_string())
        || i.v.as_object().is_none_or(|m| {
            m.keys()
                .any(|k| !matches!(k.as_str(), "dryRun" | "apiKeyId" | "olderThanDays"))
        })
    {
        return fail(400, "Invalid request");
    }
    let candidates=rows(db,"SELECT * FROM memories WHERE (?1 IS NULL OR api_key_id=?1) AND unixepoch(created_at)<unixepoch()-?2*86400 ORDER BY created_at",params![owner,days])?.into_iter().map(memory::view).collect::<Vec<_>>();
    let total = candidates
        .iter()
        .filter_map(|m| m["content"].as_str())
        .map(tokens)
        .sum::<usize>();
    let dry = i.v["dryRun"] == true || candidates.is_empty();
    let mut saved = Value::Null;
    if !dry {
        let mut grouped: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for m in &candidates {
            let k = m["key"].as_str().unwrap_or_default();
            let s = m["content"].as_str().unwrap_or_default();
            let parts = s
                .split(['.', '!', '?'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(4)
                .collect::<Vec<_>>();
            let text = if parts.len() > 3 {
                parts[..3].join(". ") + "."
            } else {
                s.to_owned()
            };
            grouped
                .entry(m["apiKeyId"].as_str().unwrap_or_default())
                .or_default()
                .push(format!(
                    "[{}] {}{text}",
                    m["type"].as_str().unwrap_or_default(),
                    if k.is_empty() {
                        String::new()
                    } else {
                        format!("{k}: ")
                    }
                ));
        }
        for (key, lines) in grouped {
            let t = now();
            let summary = memory::save(
                db,
                &json!({"apiKeyId":key,"sessionId":"","type":"semantic","key":format!("summary_{t}"),"content":format!("Resumo de {} memórias (>{days} dias):\n{}",lines.len(),lines.join("\n")),"metadata":{"summarizedCount":lines.len(),"olderThanDays":days,"generatedAt":t}}),
            )?;
            saved = summary["id"].clone()
        }
        for m in &candidates {
            db.execute("DELETE FROM memories WHERE id=?", [m["id"].as_str()])?;
        }
    }
    ok(
        json!({"candidates":candidates,"totalTokens":total,"deletedCount":if dry{0}else{candidates.len()},"summaryId":saved,"dryRun":dry}),
    )
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "memory/summarize" => return summarize(db, i),
        "memory/reindex" => {
            if i.v
                .as_object()
                .is_none_or(|m| !m.iter().all(|(k, v)| k == "force" && v.is_boolean()))
            {
                return fail(400, "Invalid request");
            }
            db.execute_batch("INSERT INTO memory_fts(memory_fts) VALUES('rebuild');INSERT INTO memory_fts(memory_fts) VALUES('optimize')")?;
            return ok(json!({"started":true,"pending":0}));
        }
        "memory/engine-status" => {
            let n: i64 = db.query_row("SELECT count(*) FROM memory_fts", [], |r| r.get(0))?;
            return ok(
                json!({"keyword":{"available":true,"backend":"FTS5","reason":"FTS5 keyword search active","rowCount":n},"embedding":{"source":null,"model":null,"dimensions":null,"available":false,"reason":"auto: no embedding source available","cacheStats":{"hits":0,"misses":0,"size":0}},"vectorStore":{"backend":"sqlite-vec","available":false,"rowCount":0,"needsReindex":n,"reason":"sqlite-vec unavailable"},"qdrant":{"enabled":false,"healthy":null,"latencyMs":null,"error":null},"rerank":{"enabled":false,"provider":null,"model":null,"available":false,"reason":"rerank disabled"}}),
            );
        }
        _ => (),
    }
    let q = i.text("query");
    if q.is_empty() {
        return status(
            400,
            json!({"message":"Invalid request","details":[{"field":"query","message":"Invalid input: expected string, received undefined"}]}),
        );
    }
    let max =
        i.v.get("maxTokens")
            .map_or(2000, |v| v.as_u64().unwrap_or_default()) as usize;
    let limit =
        i.v.get("limit")
            .map_or(20, |v| v.as_u64().unwrap_or_default());
    let strategy = i.v["strategy"].as_str().unwrap_or("hybrid");
    if !(1..=100).contains(&limit)
        || !(1..=16000).contains(&max)
        || !matches!(strategy, "exact" | "semantic" | "hybrid")
    {
        return fail(400, "Invalid request");
    }
    let search = q
        .split_whitespace()
        .take(32)
        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut total = 0;
    let mut memories = vec![];
    for mut r in rows(
        db,
        "SELECT m.id,m.type,coalesce(m.key,'') key,m.content,-rank score FROM memory_fts JOIN memories m ON m.memory_id=memory_fts.rowid WHERE memory_fts MATCH ?1 AND (?2 IS NULL OR m.api_key_id=?2) AND (m.expires_at IS NULL OR unixepoch(m.expires_at)>unixepoch()) ORDER BY rank LIMIT ?3",
        params![search, i.v["apiKeyId"].as_str(), limit],
    )? {
        let n = tokens(r["content"].as_str().unwrap_or_default());
        if total + n > max {
            continue;
        }
        total += n;
        r["tokens"] = n.into();
        r["tier"] = json!("fts5");
        r["vecScore"] = Value::Null;
        r["ftsScore"] = Value::Null;
        memories.push(r)
    }
    ok(
        json!({"memories":memories,"resolution":{"embeddingSource":null,"embeddingModel":null,"vectorStore":"sqlite-vec","strategyUsed":strategy,"rerankApplied":false,"fallbackReason":if strategy=="exact"{None}else{Some("auto: no embedding source available")}},"totalTokensUsed":total,"budgetMaxTokens":max}),
    )
}
