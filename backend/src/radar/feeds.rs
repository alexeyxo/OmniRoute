// Read the local cache only. Remote synchronization must verify signed payloads before storing them.
use super::*;
use rusqlite::OptionalExtension;
use std::sync::LazyLock;

pub(super) static SCHEMAS: LazyLock<BTreeMap<String, jsonschema::Validator>> =
    LazyLock::new(|| {
        let schemas: BTreeMap<String, Value> =
            serde_json::from_str(include_str!("../../schema/radar-feeds.json"))
                .expect("feed schemas");
        schemas
            .into_iter()
            .map(|(name, s)| {
                (
                    name,
                    jsonschema::validator_for(&s).expect("valid embedded schema"),
                )
            })
            .collect()
    });
pub(super) fn opted_in(db: &Connection) -> Result<bool> {
    Ok(
        db.query_row("SELECT opt_in FROM radar_settings WHERE id=1", [], |r| {
            r.get(0)
        })?,
    )
}
pub(super) fn consent(db: &Connection, opt_in: bool) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "UPDATE radar_settings SET opt_in=?, updated_at=datetime('now') WHERE id=1",
        [opt_in],
    )?;
    if !opt_in {
        tx.execute_batch(
            "DELETE FROM radar_feed_cache;
        DELETE FROM radar_intel_cache; DELETE FROM radar_offers_cache;
        DELETE FROM radar_promotions_cache; DELETE FROM radar_referrals_cache;
        UPDATE radar_settings SET star_pass_encrypted=NULL, star_github_token_encrypted=NULL,
        star_login=NULL, star_pass_expires_at=NULL WHERE id=1;",
        )?;
    }
    tx.commit()?;
    Ok(())
}
pub(super) fn read(db: &Connection, kind: &str) -> Result<Option<(Value, String)>> {
    let sql = match kind {
        "catalog" => {
            "SELECT version,generated_at,tier,fetched_at,payload FROM radar_feed_cache WHERE id=1"
        }
        "referrals" => {
            "SELECT generated_at,generated_at,tier,fetched_at,payload FROM radar_referrals_cache WHERE id=1"
        }
        "intel" => "SELECT version,NULL,tier,fetched_at,payload FROM radar_intel_cache WHERE id=1",
        "offers" => {
            "SELECT version,NULL,tier,fetched_at,payload FROM radar_offers_cache WHERE id=1"
        }
        "promotions" => {
            "SELECT version,NULL,NULL,fetched_at,payload FROM radar_promotions_cache WHERE id=1"
        }
        _ => anyhow::bail!("Unknown feed"),
    };
    Ok(db
        .query_row(sql, [], |r| {
            let text = |i| r.get::<_, Option<String>>(i);
            let mut meta = json!({"version":text(0)?,"fetchedAt":text(3)?});
            if kind != "promotions" {
                meta["tier"] = json!(text(2)?);
            }
            if matches!(kind, "catalog" | "referrals") {
                meta["generatedAt"] = json!(text(1)?);
            }
            Ok((meta, text(4)?.unwrap_or_default()))
        })
        .optional()?)
}
fn future(s: &str) -> Option<bool> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t > chrono::Utc::now())
}
fn active(entry: &Value) -> bool {
    entry["validUntil"].is_null() || entry["validUntil"].as_str().and_then(future) == Some(true)
}
fn valid_links(value: &Value) -> bool {
    match value {
        Value::Object(o) => o.iter().all(|(k, v)| {
            if matches!(k.as_str(), "url" | "termsUrl" | "official" | "officialUrl") && !v.is_null()
            {
                return v
                    .as_str()
                    .and_then(|s| reqwest::Url::parse(s).ok())
                    .is_some_and(|u| {
                        u.scheme() == "https" && u.username().is_empty() && u.password().is_none()
                    });
            }
            valid_links(v)
        }),
        Value::Array(a) => a.iter().all(valid_links),
        _ => true,
    }
}
fn valid_offer(o: &Value) -> bool {
    let public = &o["publicBenefit"];
    if o["partner"] != true {
        return public.is_null();
    }
    let benefit = &o["benefit"];
    if benefit["kind"] != public["kind"] || benefit["currency"] != public["currency"] {
        return false;
    }
    let key = match benefit["kind"].as_str() {
        Some("credit") => "amountMinor",
        Some("percent_off") => "basisPoints",
        Some("trial_days") => "days",
        _ => return false,
    };
    benefit[key].as_u64() > public[key].as_u64()
}
pub(super) fn parse(kind: &str, mut meta: Value, payload: &str) -> Option<Value> {
    let mut feed: Value = serde_json::from_str(payload).ok()?;
    if !SCHEMAS[kind].is_valid(&feed) || (kind != "referrals" && feed["version"] != meta["version"])
    {
        return None;
    }
    match kind {
        "intel" => {
            for row in feed["rankings"].as_array()? {
                let total = ["wins", "losses", "draws"]
                    .into_iter()
                    .try_fold(0u64, |sum, k| sum.checked_add(row[k].as_u64()?))?;
                if row["matches"].as_u64() != Some(total) {
                    return None;
                }
            }
            Some(json!({"intel":feed,"meta":meta}))
        }
        "referrals" => {
            if !valid_links(&feed) {
                return None;
            }
            let mut links = feed["referrals"].take();
            links["campaigns"].as_array_mut()?.retain(active);
            Some(json!({"fixed":links["fixed"],"campaigns":links["campaigns"],"tier":meta["tier"]}))
        }
        "offers" => {
            if !valid_links(&feed) {
                return None;
            }
            let count = feed["count"].as_u64()?;
            let offers = feed["offers"].as_array_mut()?;
            if offers.len() as u64 != count || !offers.iter().all(valid_offer) {
                return None;
            }
            offers.retain(active);
            Some(json!({"offers":offers,"meta":meta}))
        }
        "promotions" => {
            let items = feed["promotions"].as_array_mut()?;
            let count = items.len();
            items.retain(|p| {
                SCHEMAS["promotion"].is_valid(p)
                    && valid_links(p)
                    && (!matches!(
                        p["category"].as_str(),
                        Some("time_limited_promo" | "free_model_window")
                    ) || !p["validUntil"].is_null())
            });
            meta["dropped"] = json!(count - items.len());
            Some(json!({"promotions":items,"meta":meta}))
        }
        _ => None,
    }
}
fn status(db: &Connection, consent: bool) -> Result<Value> {
    let (mode,after,last)=db.query_row("SELECT star_gate_mode,star_gate_enforce_after,star_last_gate_result FROM radar_settings WHERE id=1",[],|r|{
        let text=|i|r.get::<_,Option<String>>(i);
        Ok((text(0)?,text(1)?,text(2)?))
    })?;
    // No unlock without a verified, unexpired pass.
    let state = match mode.as_deref() {
        Some("off") => "not_required",
        _ if last.as_deref() == Some("star_required") => "locked",
        Some("enforce") => match after.as_deref().map(future) {
            Some(Some(true)) => "announced",
            Some(None) => "not_required",
            _ => "locked",
        },
        _ => "not_required",
    };
    let mut feeds = json!({});
    for kind in ["catalog", "referrals", "offers", "intel"] {
        feeds[kind] = json!({"available":false});
        if consent && let Some((mut meta, _)) = read(db, kind)? {
            meta["available"] = json!(true);
            feeds[kind] = meta;
        }
    }
    Ok(
        json!({"settings":{"optIn":consent},"star":{"state":state,"login":null,"expiresAt":null,"enforceAfter":after},"feeds":feeds}),
    )
}
pub(super) async fn get_feed(
    State(app): State<App>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
) -> Response {
    app.store
        .run(move |db| {
            let kind = uri.path().rsplit('/').next().unwrap_or_default();
            let consent = opted_in(db)?;
            if kind == "status" {
                return Ok(ok(status(db, consent)?));
            }
            let mut empty = match kind {
                "intel" => json!({"intel":null,"meta":null}),
                "referrals" => json!({"fixed":[],"campaigns":[],"tier":null}),
                _ => json!({(kind):[],"meta":null}),
            };
            if (consent || kind == "promotions")
                && let Some((meta, body)) = read(db, kind)?
            {
                if kind == "referrals" {
                    empty["tier"] = meta["tier"].clone();
                }
                if let Some(data) = parse(kind, meta, &body) {
                    return Ok(ok(data));
                }
            }
            Ok(ok(empty))
        })
        .await
        .unwrap_or_else(internal)
}
