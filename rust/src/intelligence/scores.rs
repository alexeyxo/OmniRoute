use super::*;
use feeds::Boards;
use std::collections::BTreeSet;

pub(super) struct Score {
    model: String,
    category: String,
    score: f64,
    confidence: &'static str,
    elo: Option<f64>,
}

// The source is independent of both other feeds and explicit operator scores.
// Replace inside the caller's transaction, counting only obsolete pairs as pruned.
pub(super) fn replace(db: &Connection, source: &str, data: &[Score]) -> Result<usize> {
    let mut removed = db
        .prepare("SELECT model,category FROM model_intelligence WHERE source=?")?
        .query_map([source], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let mut write=db.prepare("INSERT OR REPLACE INTO model_intelligence(model,source,category,score,confidence,elo_raw,expires_at)
        VALUES(?,?,?,?,?,?,?)")?;
    let expiry = (source == "arena_elo").then(|| {
        (Utc::now() + chrono::Duration::days(7)).to_rfc3339_opts(SecondsFormat::Millis, true)
    });
    for row in data {
        removed.remove(&(row.model.clone(), row.category.clone()));
        write.execute(params![
            row.model,
            source,
            row.category,
            row.score,
            row.confidence,
            row.elo,
            expiry
        ])?;
    }
    let mut del =
        db.prepare("DELETE FROM model_intelligence WHERE source=? AND model=? AND category=?")?;
    for (m, c) in &removed {
        del.execute(params![source, m, c])?;
    }
    Ok(removed.len())
}

fn known(key: &str, name: &str) -> bool {
    META[key]
        .as_array()
        .unwrap()
        .binary_search_by(|v| v.as_str().unwrap().cmp(name))
        .is_ok()
}

pub(super) fn tiers(db: &Connection, dry: bool) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let mut scores = vec![];
    let present: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='model_capabilities')",
        [],
        |r| r.get(0),
    )?;
    if present {
        let sql="SELECT lower(model_id) AS model, max(tool_call=1) AS tools, max(reasoning=1) AS reasoning,
            max(limit_context) AS context FROM model_capabilities WHERE model_id<>'' GROUP BY lower(model_id)";
        for row in native::rows(&tx, sql, [])? {
            let model = row["model"].as_str().unwrap();
            if known("retired", model) || known("retired", model.rsplit('/').next().unwrap()) {
                continue;
            }
            let (tier, confidence) = if row["reasoning"] == 1 {
                ("premium", "high")
            } else if row["tools"] == 1 && row["context"].as_i64().unwrap_or_default() >= 128000 {
                ("standard", "medium")
            } else if row["tools"] == 1 {
                ("fast", "low")
            } else {
                ("budget", "low")
            };
            for (category, score) in META["tiers"][tier].as_object().unwrap() {
                scores.push(Score {
                    model: model.into(),
                    category: category.clone(),
                    score: score.as_f64().unwrap(),
                    elo: None,
                    confidence,
                });
            }
        }
    }
    let pruned = if dry {
        0
    } else {
        replace(&tx, "models_dev_tier", &scores)?
    };
    tx.commit()?;
    Ok(json!({"upserted":scores.len(),"pruned":pruned}))
}

fn base_name(model: &str) -> Option<&str> {
    let aliases = &META["aliases"];
    if let Some(base) = aliases[model]
        .as_str()
        .or_else(|| aliases[model.rsplit('/').next()?].as_str())
    {
        return (base != model).then_some(base);
    }
    let (base, effort) = model.rsplit_once('-')?;
    let alias = matches!(
        effort,
        "none" | "low" | "medium" | "high" | "xhigh" | "max" | "free"
    ) || (effort == "ultra" && META["ultra"].as_array()?.iter().any(|v| v == base));
    (alias && known("models", base)).then_some(base)
}

fn normalize(name: &str) -> String {
    let mut name = name.to_lowercase();
    if let Some((prefix, tag)) = name.trim_end().rsplit_once('(')
        && tag.strip_suffix(')').is_some_and(|s| !s.contains(')'))
    {
        name = prefix.trim_end().into();
    }
    if let Some((vendor, id)) = name.split_once('/')
        && matches!(
            vendor,
            "anthropic"
                | "openai"
                | "google"
                | "meta"
                | "mistral"
                | "deepseek"
                | "xai"
                | "cohere"
                | "qwen"
                | "alibaba"
                | "nvidia"
                | "01-ai"
                | "zerox"
                | "together"
                | "fireworks"
                | "perplexity"
                | "ai21"
        )
    {
        return id.into();
    }
    name
}

pub(super) fn transform(boards: &Boards) -> Vec<Score> {
    let mut data = vec![];
    for (name, rows) in &boards.boards {
        let categories: &[&str] = if *name == "text" {
            &["default", "review", "documentation", "debugging"]
        } else {
            &["coding"]
        };
        let (min, max) = rows
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), m| {
                (min.min(m.score), max.max(m.score))
            });
        let scale = if max > min { max - min } else { 1. };
        for m in rows {
            let model = normalize(&m.model);
            let confidence = if m.votes >= 5000. {
                "high"
            } else if m.votes >= 1000. {
                "medium"
            } else {
                "low"
            };
            let score = ((0.4 + 0.58 * ((m.score - min) / scale)) * 10000.).round() / 10000.;
            for &category in categories {
                data.push(Score {
                    model: model.clone(),
                    category: category.into(),
                    elo: Some(m.score),
                    confidence,
                    score,
                });
            }
        }
    }
    let mut index: BTreeMap<_, _> = data
        .iter()
        .enumerate()
        .map(|(i, m)| ((m.model.clone(), m.category.clone()), i))
        .collect();
    let mut best = BTreeMap::new();
    for m in &data {
        if let Some(base) = base_name(&m.model) {
            let key = (base.to_owned(), m.category.clone());
            if best.get(&key).is_none_or(|old: &Score| old.score < m.score) {
                best.insert(
                    key,
                    Score {
                        model: base.into(),
                        category: m.category.clone(),
                        elo: m.elo,
                        confidence: m.confidence,
                        score: m.score,
                    },
                );
            }
        }
    }
    for (k, m) in best {
        match index.remove(&k) {
            Some(i) if m.score > data[i].score => data[i] = m,
            None => data.push(m),
            _ => {}
        }
    }
    data
}
