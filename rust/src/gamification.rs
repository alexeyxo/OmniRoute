// Local dashboard state, backed by the same SQLite tables as the TypeScript service.
use super::*;
use axum::{
    body::{Body, Bytes},
    extract::Query,
    http::{HeaderMap, Method, Uri},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{collections::BTreeMap, sync::LazyLock};
mod community;
mod events;
mod leaderboard;
pub(crate) use events::request;
mod transfer;
mod validate;
type Params = BTreeMap<String, String>;

pub fn routes() -> Router<App> {
    let mut r = Router::new();
    for name in [
        "badges",
        "badges/earned",
        "level",
        "leaderboard",
        "anomalies",
        "rotate",
        "transfer",
        "stream",
        "notifications",
        "invite",
        "invite/redeem",
        "servers",
        "federation/leaderboard",
        "federation/score",
    ] {
        let methods = match name {
            "invite" | "servers" => get(handle).post(handle).delete(handle).options(options),
            "invite/redeem" | "federation/score" | "rotate" => post(handle).options(options),
            "transfer" => get(handle).post(handle).options(options),
            "stream" | "notifications" => get(handle),
            _ => get(handle).options(options),
        };
        r = r.route(&format!("/api/gamification/{name}"), methods);
    }
    r
}
async fn options() -> Response {
    (StatusCode::NO_CONTENT, native::CORS).into_response()
}
fn ok(value: Value) -> Response {
    (native::CORS, Json(value)).into_response()
}
fn invalid(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        native::CORS,
        Json(json!({"error":msg})),
    )
        .into_response()
}
fn param<'a>(q: &'a Params, name: &str) -> Option<&'a str> {
    q.get(name).map(String::as_str).filter(|s| !s.is_empty())
}
// These public projections have an explicit select list and preserve SQL NULLs.
fn rows(db: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(sql)?;
    Ok(stmt
        .query_map(p, |r| admin::row_value(r, true))?
        .collect::<rusqlite::Result<_>>()?)
}
async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(q): Query<Params>,
    bytes: Bytes,
) -> Response {
    if let Some(endpoint) = uri.path().strip_prefix("/api/gamification/federation/") {
        return community::federation(app, &headers, endpoint, &q, &bytes).await;
    }
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    if uri.path().ends_with("/notifications") {
        return events::notifications(app, param(&q, "apiKeyId"));
    }
    if uri.path().ends_with("/stream") {
        return leaderboard::stream(app, param(&q, "scope"));
    }
    if uri.path().ends_with("/servers") && method == Method::POST {
        return community::connect(app, &bytes).await;
    }
    app.store
        .run(move |db| {
            let key = param(&q, "apiKeyId");
            let path = uri.path().trim_start_matches("/api/gamification/");
            if method == Method::DELETE {
                return community::delete(db, path, param(&q, "id"));
            }
            if method == Method::POST {
                let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
                    return Ok(invalid("Invalid JSON body"));
                };
                if path.starts_with("invite") {
                    return community::invite(db, path, &v);
                }
                return if path == "rotate" {
                    leaderboard::rotate(db, &v)
                } else {
                    transfer::send(db, &v)
                };
            }
            match path {
                "servers" | "invite" => community::list(db, path, key),
                "level" => level(db, key),
                "badges" => badges(db, param(&q, "category")),
                "badges/earned" => earned(db, key),
                "leaderboard" => leaderboard::report(db, &q, key),
                "anomalies" => anomalies(db),
                "transfer" => transfer::history(db, key),
                _ => unreachable!(),
            }
        })
        .await
        .unwrap_or_else(internal)
}
fn level(db: &Connection, key: Option<&str>) -> Result<Response> {
    let level = if let Some(id) = key {
        native::rows(db,"SELECT api_key_id,total_xp,current_level,updated_at FROM user_levels WHERE api_key_id=?",[id])?.pop().unwrap_or_default()
    } else {
        let (xp, updated): (i64, String) = db.query_row(
            "SELECT COALESCE(SUM(total_xp),0),COALESCE(MAX(updated_at),'') FROM user_levels",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let n = calculate_level(xp);
        json!({"apiKeyId":"*","totalXp":xp,"currentLevel":n,"updatedAt":updated})
    };
    let mut stmt=db.prepare("SELECT value FROM key_value WHERE namespace='gamification:streaks' AND (?1 IS NULL OR key=?1)")?;
    let (mut current, mut longest) = (0, 0);
    for row in stmt.query_map([key], |r| r.get::<_, String>(0))? {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            current = current.max(v["currentStreak"].as_i64().unwrap_or_default());
            longest = longest.max(v["longestStreak"].as_i64().unwrap_or_default());
        }
    }
    Ok(ok(
        json!({"level":level,"streak":{"current":current,"longest":longest}}),
    ))
}
static BADGES: LazyLock<Vec<Value>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../schema/badges.json")).unwrap());
fn badges(db: &Connection, category: Option<&str>) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    {
        let mut stmt=tx.prepare("INSERT OR IGNORE INTO badge_definitions(id,name,description,icon,category,rarity,criteria,hidden) VALUES(?,?,?,?,?,?,?,?)")?;
        for b in BADGES.iter() {
            stmt.execute(params![
                b["id"].as_str(),
                b["name"].as_str(),
                b["description"].as_str(),
                b["icon"].as_str(),
                b["category"].as_str(),
                b["rarity"].as_str(),
                b["criteria"].as_str(),
                b["hidden"].as_i64()
            ])?;
        }
    }
    let items = rows(
        &tx,
        "SELECT id,name,description,icon,category,rarity,criteria,hidden,created_at AS createdAt FROM badge_definitions WHERE ?1 IS NULL OR category=?1",
        [category],
    )?;
    tx.commit()?;
    Ok(ok(json!({"badges":items})))
}
fn earned(db: &Connection, key: Option<&str>) -> Result<Response> {
    let items=rows(db,"SELECT COALESCE(?1,'*') AS apiKeyId,ub.badge_id AS badgeId,MIN(ub.unlocked_at) AS unlockedAt,bd.name AS badgeName,bd.description AS badgeDescription,bd.icon AS badgeIcon,bd.category AS badgeCategory,bd.rarity AS badgeRarity
 FROM user_badges ub JOIN badge_definitions bd ON bd.id=ub.badge_id WHERE ?1 IS NULL OR ub.api_key_id=?1 GROUP BY ub.badge_id",[key])?;
    Ok(ok(json!({"badges":items})))
}
fn anomalies(db: &Connection) -> Result<Response> {
    let mut stats = native::rows(
        db,
        "SELECT api_key_id,SUM(xp_earned) AS xp_last_hour FROM xp_audit_log WHERE created_at>datetime('now','-1 hour') GROUP BY +api_key_id",
        [],
    )?;
    let count = stats.len().max(1) as f64;
    let total = |v: &Value| v["xpLastHour"].as_f64().unwrap_or_default();
    let mean = stats.iter().map(total).sum::<f64>() / count;
    let variance = if mean == 0. {
        1.
    } else {
        stats.iter().map(|v| total(v).powi(2)).sum::<f64>() / count - mean * mean
    };
    stats.retain(|v| total(v) > 1000.);
    for v in &mut stats {
        v["zScore"] = json!(if variance > 0. {
            (total(v) - mean) / variance.sqrt()
        } else {
            0.
        });
    }
    Ok(ok(json!({"anomalies":stats})))
}

fn calculate_level(xp: i64) -> i32 {
    let mut remaining = xp.min(9_007_199_254_740_991);
    let mut n = 1;
    loop {
        let cost = (100. * f64::from(n + 1).powf(1.5)).floor() as i64;
        if remaining < cost {
            break;
        }
        n += 1;
        remaining -= cost;
    }
    n
}
