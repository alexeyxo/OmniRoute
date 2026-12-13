use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use std::{collections::BTreeSet, sync::LazyLock};
mod totals;
static DATA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/free-tier.json")).expect("free tier metadata")
});
const HEADERS: [(&str, &str); 3] = [
    ("access-control-allow-origin", "*"),
    ("access-control-allow-methods", "GET, OPTIONS"),
    (
        "access-control-allow-headers",
        "Content-Type, Authorization",
    ),
];
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn number(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}
fn identity(v: &Value) -> (&str, &str) {
    (text(&v["provider"]), text(&v["modelId"]))
}
fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn promotions(db: &Connection, now: DateTime<Utc>) -> Result<Value> {
    let Some(feed) = feeds::read(db, "promotions")?
        .and_then(|(meta, payload)| feeds::parse("promotions", meta, &payload))
    else {
        return Ok(Value::Null);
    };
    let mut best = BTreeMap::new();
    for row in feed["promotions"].as_array().into_iter().flatten() {
        let amount = &row["amount"];
        if row["scope"] != "api"
            || amount["kind"] != "tokens"
            || amount["period"] == "other"
            || row["gates"].as_array().is_some_and(|v| !v.is_empty())
        {
            continue;
        }
        let date = |k: &str| {
            DateTime::parse_from_rfc3339(text(&row[k]))
                .ok()
                .map(|t| t.to_utc())
        };
        let Some(end) = date("validUntil") else {
            continue;
        };
        if end <= now || date("startsAt").is_some_and(|t| t > now) {
            continue;
        }
        let n = number(&amount["count"]) * if amount["period"] == "daily" { 30 } else { 1 };
        let entry = best.entry(text(&row["provider"])).or_insert((n, end));
        if n > entry.0 {
            *entry = (n, end);
        }
    }
    Ok(
        json!({"tokens":best.values().map(|p|p.0).sum::<u64>(),"count":best.len(),
        "nextExpiry":best.values().map(|p|p.1).min().map(iso),"asOf":iso(now)}),
    )
}
fn project(v: &Value, merged: bool) -> Value {
    let mut row = json!({});
    for key in [
        "provider",
        "modelId",
        "displayName",
        "monthlyTokens",
        "creditTokens",
        "freeType",
        "poolKey",
        "tos",
        "trainsOnPrompts",
        "eligibilityGate",
        "gates",
        "enabled",
    ] {
        if let Some(value) = v.get(key)
            && (merged || key != "enabled")
        {
            row[key] = value.clone();
        }
    }
    let (provider, id) = identity(v);
    if let Some(hard_stop) = DATA["hardStops"].get(format!("{provider}:{id}")) {
        row["hardStopGuaranteed"] = hard_stop.clone();
    }
    row
}
fn build(db: &Connection, private: bool, exclude: bool) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let catalog = catalog::load(&tx)?;
    let base = catalog::release();
    let release = base["entries"].as_array().unwrap();
    let ids: BTreeSet<_> = release.iter().map(identity).collect();
    let meta = &catalog["meta"];
    let overlay = if meta["olderThanRelease"] == true {
        &Value::Null
    } else {
        meta
    };
    let mut entries: Vec<_> = catalog["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["freeType"] != "other")
        .map(|m| project(m, !meta.is_null()))
        .collect();
    let now = Utc::now();
    let mut body = totals::compute(&entries, exclude);
    let headline = totals::compute(&entries, true);
    body["realTokens"] = headline["steadyRecurringTokens"].clone();
    body["socialGatedTokens"] = headline["socialGatedRecurringTokens"].clone();
    let served = !overlay.is_null();
    totals::row_sum(
        &mut body,
        overlay,
        if served { release } else { &entries },
        now.date_naive(),
    );
    entries.retain(|m| m["enabled"] != false && !(exclude && m["tos"] == "avoid"));
    entries.sort_by_key(|m| std::cmp::Reverse(number(&m["monthlyTokens"])));
    for row in &mut entries {
        let (provider, model) = identity(row);
        let routable = DATA["providers"]
            .as_array()
            .unwrap()
            .binary_search_by(|p| text(p).cmp(provider))
            .is_ok();
        row["inRelease"] = json!(ids.contains(&(provider, model)));
        row["routable"] = json!(routable);
    }
    body["modelCount"] = json!(entries.len());
    body["perModel"] = Value::Array(entries);
    let used = if private {
        Some(tx.query_row(include_str!("summary/usage.sql"), [], |r| {
            r.get::<_, u64>(0)
        })?)
    } else {
        None
    };
    body["usedThisMonth"] = json!(used);
    body["remaining"] =
        json!(used.map(|n| number(&body["steadyRecurringTokens"]).saturating_sub(n)));
    let updated = if served {
        &overlay["generatedAt"]
    } else {
        &base["curatedAt"]
    };
    body["catalogUpdatedAt"] = updated.clone();
    body["catalogSource"] = json!(if served { "radar-overlay" } else { "baseline" });
    body["source"] = json!({"kind":if served{"radar"}else{"release"},"version":overlay["version"],"generatedAt":updated,"servedAt":iso(now)});
    body["priceReference"] = overlay["priceReference"].clone();
    body["noCredentialProviders"] = DATA["noCredentialProviders"].clone();
    body["activePromotions"] = promotions(&tx, now)?;
    tx.commit()?;
    Ok(body)
}
pub(super) async fn options() -> Response {
    (StatusCode::NO_CONTENT, HEADERS).into_response()
}
pub(super) async fn get(
    State(app): State<App>,
    Query(q): Query<BTreeMap<String, String>>,
    access: Option<axum::Extension<PrivateUsage>>,
) -> Response {
    let exclude = q.get("excludeTosAvoid").is_some_and(|v| v == "1");
    match app
        .store
        .run(move |db| build(db, access.is_some(), exclude))
        .await
    {
        Ok(body) => (
            HEADERS,
            [("cache-control", "private, no-store")],
            Json(body),
        )
            .into_response(),
        Err(e) => internal(e),
    }
}
