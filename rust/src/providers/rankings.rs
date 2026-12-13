use super::*;
use rusqlite::Connection;
use std::{collections::BTreeSet, sync::LazyLock};
mod usage;

static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/ranking-providers.json"))
        .expect("ranking metadata")
});

struct Filters {
    limit: usize,
    category: Option<String>,
    available: bool,
    configured: bool,
    reliability: bool,
    usage: Option<i64>,
}

impl Filters {
    fn parse(mut query: BTreeMap<String, String>) -> Result<Self, Value> {
        query.retain(|_, v| !v.is_empty());
        let mut details = json!({});
        for (k, schema) in [
            ("category", json!({"type":"string","maxLength":50})),
            ("usageRange", json!({"enum":["1h","24h","7d","30d"]})),
            ("sortBy", json!({"enum":["elo","reliability"]})),
        ] {
            if let Some(v) = query.get(k)
                && let Err(message) = validation::field(&schema, Some(&json!(v)))
            {
                details[k] = json!([message]);
            }
        }
        if details != json!({}) {
            return Err(json!({"error":"Invalid query parameters","details":details}));
        }
        let limit = query
            .get("limit")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 1.0)
            .map_or(50, |n| n.round().min(100.0) as usize);
        let flag = |k: &str| matches!(query.get(k).map(String::as_str), Some("1" | "true" | "yes"));
        let reliability = query.get("sortBy").is_some_and(|s| s == "reliability");
        let hours = match query.get("usageRange").map(String::as_str) {
            Some("1h") => 1,
            Some("7d") => 168,
            Some("30d") => 720,
            _ => 24,
        };
        Ok(Self {
            limit,
            reliability,
            configured: flag("configuredOnly"),
            available: flag("availableOnly"),
            usage: (reliability || flag("withUsage")).then_some(hours),
            category: query.remove("category"),
        })
    }
}

#[derive(Default)]
struct Scores(BTreeMap<String, (usize, Value)>);
fn score(row: &Value) -> f64 {
    row["score"].as_f64().unwrap_or_default()
}
impl Scores {
    fn read(db: &Connection, category: Option<String>) -> Result<Self> {
        let mut scores = Self::default();
        let sql = "SELECT model,score,elo_raw,confidence,category FROM model_intelligence
            WHERE source='arena_elo' AND (?1 IS NULL OR category=?1) ORDER BY model,category";
        for (i, entry) in native::rows(db, sql, [category])?.into_iter().enumerate() {
            let key = entry["model"].as_str().unwrap_or_default().to_lowercase();
            let (_, best) = scores.0.entry(key).or_insert((i, Value::Null));
            if best.is_null() || score(&entry) > score(best) {
                *best = entry;
            }
        }
        Ok(scores)
    }

    fn find(&self, id: &str) -> Option<&Value> {
        let id = id.to_lowercase();
        if let Some((_, v)) = self.0.get(&id) {
            return Some(v);
        }
        // "v2.6.1" falls back to "v2" before trying family prefixes.
        let mut base = id.as_str();
        while let Some((prefix, n)) = base.rsplit_once('.')
            && !n.is_empty()
            && n.bytes().all(|c| c.is_ascii_digit())
        {
            base = prefix;
        }
        if let Some((_, v)) = self.0.get(base) {
            return Some(v);
        }
        // Only a dot or dash can separate a prefix. SQL order breaks score ties.
        id.match_indices(['.', '-'])
            .filter_map(|(i, _)| self.0.get(&id[..i]))
            .max_by(|a, b| score(&a.1).total_cmp(&score(&b.1)).then(b.0.cmp(&a.0)))
            .map(|(_, v)| v)
    }

    fn rank(&self, provider: &Value, custom: Option<&Value>) -> Option<Value> {
        let mut seen = BTreeSet::new();
        let mut matches = Vec::new();
        for m in provider["models"].as_array()? {
            let id = m[0].as_str()?;
            seen.insert(id);
            if let Some(entry) = self.find(id) {
                matches.push((id, &m[1], entry));
            }
        }
        for m in custom.and_then(Value::as_array).into_iter().flatten() {
            let Some(id) = m["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            if seen.insert(id)
                && let Some(entry) = self.find(id)
            {
                let name = if m["name"].as_str().is_some_and(|s| !s.is_empty()) {
                    &m["name"]
                } else {
                    &m["id"]
                };
                matches.push((id, name, entry));
            }
        }
        matches.sort_by(|a, b| score(b.2).total_cmp(&score(a.2)));
        let (id, name, top) = *matches.first()?;
        let mut row = json!({});
        for (k, v) in provider.as_object()? {
            if k != "models" {
                row[k] = v.clone();
            }
        }
        let mut model = json!({"modelId":id,"score":top["score"],"eloRaw":top["eloRaw"],
            "confidence":top["confidence"],"category":top["category"]});
        if !name.is_null() {
            model["modelName"] = name.clone();
        }
        row["topModel"] = model;
        row["averageScore"] =
            json!(matches.iter().map(|(_, _, v)| score(v)).sum::<f64>() / matches.len() as f64);
        row["modelCount"] = json!(matches.len());
        Some(row)
    }
}

fn rankings(db: &Connection, f: Filters) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let scores = Scores::read(&tx, f.category)?;
    let custom = dashboard::values(&tx, "customModels")?;
    let mut rows: Vec<_> = CATALOG["providers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| scores.rank(p, custom.get(p["id"].as_str()?)))
        .collect();
    rows.sort_by(|a, b| score(&b["topModel"]).total_cmp(&score(&a["topModel"])));
    if f.available || f.configured || f.usage.is_some() {
        usage::attach(&tx, &mut rows, f.configured, f.available, f.usage)?;
    }
    tx.commit()?;
    if f.reliability {
        let rate = |v: &Value| {
            v["reliability"]["usage"]["successRate"]
                .as_f64()
                .unwrap_or(-1.0)
        };
        rows.sort_by(|a, b| rate(b).total_cmp(&rate(a)));
    }
    rows.truncate(f.limit);
    Ok(json!({"rankings":rows}))
}
pub(super) async fn options() -> Response {
    (StatusCode::NO_CONTENT, native::CORS).into_response()
}
pub(super) async fn list(
    State(app): State<App>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let filters = match Filters::parse(q) {
        Ok(f) => f,
        Err(e) => return (StatusCode::BAD_REQUEST, native::CORS, Json(e)).into_response(),
    };
    match app.store.run(move |db| rankings(db, filters)).await {
        Ok(body) => (native::CORS, Json(body)).into_response(),
        Err(e) => internal(e),
    }
}
