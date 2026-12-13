// The directory, model catalogue and weekly rankings are separate feeds.
// Preserve catalogue order when token totals are tied.
use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::HashMap;
use tokio::fs;

const BASE: &str = "https://openrouter.ai/api/frontend/v1";
const FILE: &str = "openrouter-provider-stats.json";
fn ttl() -> i64 {
    env::var("OPENROUTER_PROVIDER_STATS_TTL_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(86_400_000)
}
fn rows(feed: &Value) -> impl Iterator<Item = &Value> {
    feed["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v.is_object())
}
fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}
fn directory(row: &Value) -> Option<(&str, Value)> {
    let slug = nonempty(&row["slug"])?;
    for name in ["displayName", "name"] {
        if let Some(v) = row.get(name) {
            nonempty(v)?;
        }
    }
    let mut out = json!({"slug":slug,"displayName":row.get("displayName").or_else(||row.get("name")).unwrap_or(&row["slug"])});
    if let Some(v) = row.get("headquarters") {
        out["headquarters"] = json!(v.as_str()?);
    }
    if !row["statusPageUrl"].is_null() {
        out["statusPageUrl"] = json!(row["statusPageUrl"].as_str()?);
    }
    if let Some(v) = row.get("byokEnabled") {
        out["byokEnabled"] = json!(v.as_bool()?);
    }
    if let Some(icon) = row.get("icon")
        && let Some(url) = icon.as_object()?.get("url")
    {
        out["iconUrl"] = json!(url.as_str()?);
    }
    if let Some(policy) = row.get("dataPolicy") {
        let mut filtered = json!({});
        for (k, v) in policy.as_object()? {
            match k.as_str() {
                "training" | "retainsPrompts" => filtered[k] = json!(v.as_bool()?),
                "termsOfServiceURL" | "privacyPolicyURL" => filtered[k] = json!(v.as_str()?),
                _ => {}
            }
        }
        out["dataPolicy"] = filtered;
    }
    Some((slug, out))
}
fn variant(v: &Value) -> Option<&str> {
    v.get("variant").map_or(Some("standard"), Value::as_str)
}
fn number(v: &Value, k: &str) -> Option<f64> {
    v.get(k)
        .map_or(Some(0.0), Value::as_f64)
        .filter(|n| *n >= 0.0)
}
fn aggregate(directory_feed: &Value, catalog: &Value, ranking: &Value) -> Vec<Value> {
    let mut usage = HashMap::new();
    for row in rows(ranking) {
        let (Some(model), Some(variant), Some(prompt), Some(completion), Some(count)) = (
            nonempty(&row["model_permaslug"]),
            variant(row),
            number(row, "total_prompt_tokens"),
            number(row, "total_completion_tokens"),
            number(row, "count"),
        ) else {
            continue;
        };
        let entry = usage.entry((model, variant)).or_insert((0.0, 0.0));
        entry.0 += prompt + completion;
        entry.1 += count;
    }
    let mut directory: HashMap<_, _> = rows(directory_feed).filter_map(directory).collect();
    let mut order = vec![];
    let mut totals = HashMap::new();
    for row in rows(catalog) {
        let ep = &row["endpoint"];
        let (Some(model), Some(variant), Some(slug)) = (
            nonempty(&row["permaslug"]),
            variant(ep),
            nonempty(&ep["provider_slug"]),
        ) else {
            continue;
        };
        let entry = totals.entry(slug).or_insert_with(|| {
            order.push(slug);
            (0usize, 0.0_f64, 0.0_f64)
        });
        entry.0 += 1;
        if let Some((tokens, count)) = usage.get(&(model, variant)) {
            entry.1 += tokens;
            entry.2 += count;
        }
    }
    order.sort_by(|a, b| totals[b].1.total_cmp(&totals[a].1));
    order
        .into_iter()
        .enumerate()
        .map(|(index, slug)| {
            let mut row = directory
                .remove(slug)
                .unwrap_or_else(|| json!({"slug":slug,"displayName":slug}));
            let (models, tokens, requests) = totals[slug];
            row["modelCount"] = json!(models);
            row["totalTokens"] = json!(tokens);
            row["totalRequests"] = json!(requests);
            row["popularityRank"] = json!(index + 1);
            row
        })
        .collect()
}
async fn fetch(app: &App, path: &str) -> Result<Value> {
    let base = env::var("OMNIROUTE_OPENROUTER_STATS_URL").unwrap_or_else(|_| BASE.into());
    let url = format!("{}/{path}", base.trim_end_matches('/'));
    let response = app
        .client
        .get(crate::endpoint(&url))
        .header("accept", "application/json")
        .header("user-agent", "OmniRoute/2.0")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| {
            anyhow::anyhow!(if e.is_timeout() {
                "The operation was aborted due to timeout"
            } else {
                "fetch failed"
            })
        })?;
    let status = response.status();
    anyhow::ensure!(
        status.is_success(),
        "{BASE}/{path} returned {}: {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or_default()
    );
    Ok(response.json().await?)
}
fn view(
    data: Vec<Value>,
    source: &str,
    stale: Option<bool>,
    at: Option<&str>,
    error: Option<String>,
) -> Value {
    let mut meta = json!({"source":source,"count":data.len()});
    if let Some(s) = stale {
        meta["stale"] = json!(s);
    }
    if let Some(t) = at {
        meta["cachedAt"] = json!(t);
    }
    if let Some(e) = error {
        meta["error"] = json!(e);
    }
    json!({"object":"list","data":data,"meta":meta})
}
#[derive(serde::Deserialize)]
struct Cache {
    #[serde(rename = "fetchedAt")]
    at: String,
    data: Vec<Value>,
}
async fn load(app: &App, force: bool) -> Value {
    let server = app.server.as_ref().unwrap();
    let _guard = server.provider_stats_lock.lock().await;
    let dir = server.data.join("cache");
    let path = dir.join(FILE);
    let cached = if force {
        None
    } else {
        fs::read(&path)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Cache>(&bytes).ok())
    };
    if let Some(ref c) = cached
        && let Ok(at) = DateTime::parse_from_rfc3339(&c.at)
        && Utc::now()
            .timestamp_millis()
            .saturating_sub(at.timestamp_millis())
            < ttl()
    {
        return view(c.data.clone(), "cache", Some(false), Some(&c.at), None);
    }
    match tokio::try_join!(
        fetch(app, "all-providers"),
        fetch(app, "catalog/models"),
        fetch(app, "rankings/models?view=week")
    ) {
        Ok((dir_feed, catalog, ranking)) => {
            let data = aggregate(&dir_feed, &catalog, &ranking);
            let cache = json!({"fetchedAt":Utc::now().to_rfc3339_opts(SecondsFormat::Millis,true),"data":data});
            let temp = dir.join(format!("{FILE}.{}", uuid::Uuid::new_v4()));
            if fs::create_dir_all(&dir).await.is_ok()
                && (fs::write(&temp, cache.to_string()).await.is_err()
                    || fs::rename(&temp, &path).await.is_err())
            {
                let _ = fs::remove_file(&temp).await;
            }
            view(data, "fresh", (!force).then_some(false), None, None)
        }
        Err(e) if force => view(vec![], "error", None, None, Some(e.to_string())),
        Err(_) => match cached {
            Some(c) => view(c.data, "stale-cache", Some(true), Some(&c.at), None),
            None => view(vec![], "fresh", Some(true), None, None),
        },
    }
}
pub(super) async fn handle(
    State(app): State<App>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    Json(load(&app, q.get("refresh").is_some_and(|s| s == "true")).await)
}
pub(crate) fn start(app: &App) {
    if cfg!(test)
        || env::var("OPENROUTER_PROVIDER_STATS_ENABLED").as_deref() == Ok("false")
        || matches!(
            env::var("OMNIROUTE_STORE_EDITION").as_deref(),
            Ok("1" | "true")
        )
    {
        return;
    }
    let mut stop = app.server.as_ref().unwrap().shutdown.subscribe();
    let weak = Arc::downgrade(app);
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_millis(ttl() as u64));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {_=stop.changed()=>break,_=timer.tick()=>{}}
            let Some(app) = weak.upgrade() else {
                break;
            };
            tokio::select! {_=stop.changed()=>break,_=load(&app,true)=>{}}
        }
    });
}
