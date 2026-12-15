use super::*;
use chrono::{SecondsFormat, Utc};
use std::{convert::Infallible, time::Duration};

// The native SQLite queue owns one connection. A temporary table keeps pending
// notifications process-local and rolls them back with a failed award.
const BUFFER: &str =
    "CREATE TEMP TABLE IF NOT EXISTS badge_events(key TEXT,event TEXT,added INTEGER)";
fn award(db: &Connection, key: &str, action: &str, points: i64, meta: Value) -> Result<i64> {
    db.execute(
        "INSERT INTO xp_audit_log(api_key_id,action,xp_earned,metadata) VALUES(?,?,?,?)",
        params![key, action, points, meta.to_string()],
    )?;
    let count=db.query_row("INSERT INTO xp_action_counts(api_key_id,action,count) VALUES(?,?,1) ON CONFLICT(api_key_id,action) DO UPDATE SET count=count+1,updated_at=datetime('now') RETURNING count",params![key,action],|r|r.get(0))?;
    let xp=db.query_row("INSERT INTO user_levels(api_key_id,total_xp) VALUES(?,?) ON CONFLICT(api_key_id) DO UPDATE SET total_xp=total_xp+excluded.total_xp,updated_at=datetime('now') RETURNING total_xp",params![key,points],|r|r.get(0))?;
    db.execute(
        "UPDATE user_levels SET current_level=?1 WHERE api_key_id=?2 AND current_level!=?1",
        params![calculate_level(xp), key],
    )?;
    db.execute("INSERT INTO leaderboard(api_key_id,scope,score) VALUES(?1,'global',?2),(?1,'monthly',?2),(?1,'weekly',?2) ON CONFLICT(api_key_id,scope) DO UPDATE SET score=score+excluded.score,updated_at=datetime('now')",params![key,points])?;
    Ok(count)
}
fn unlock(db: &Connection, key: &str, badge: &str) -> Result<()> {
    if db.execute(
        "INSERT OR IGNORE INTO user_badges(api_key_id,badge_id) VALUES(?,?)",
        [key, badge],
    )? == 0
    {
        return Ok(());
    }
    award(db, key, "badge_unlock", 10, json!({"badgeId":badge}))?;
    let row = native::rows(
        db,
        "SELECT name,description,icon,rarity FROM badge_definitions WHERE id=?",
        [badge],
    )?
    .pop()
    .unwrap_or_default();
    let now = Utc::now();
    let event = json!({"badgeId":badge,"badgeName":row["name"].as_str().unwrap_or(badge),
 "badgeDescription":row["description"].as_str().unwrap_or(""),"badgeIcon":row["icon"].as_str().unwrap_or("award"),
 "badgeRarity":row["rarity"].as_str().unwrap_or("common"),"unlockedAt":now.to_rfc3339_opts(SecondsFormat::Millis,true)});
    db.execute_batch(BUFFER)?;
    db.execute(
        "INSERT INTO temp.badge_events VALUES(?,?,?)",
        params![key, event.to_string(), now.timestamp()],
    )?;
    db.execute("DELETE FROM temp.badge_events WHERE added<?1 OR (key=?2 AND rowid NOT IN(SELECT rowid FROM temp.badge_events WHERE key=?2 ORDER BY rowid DESC LIMIT 50))",params![now.timestamp()-120,key])?;
    Ok(())
}
fn streak(db: &Connection, key: &str) -> Result<i64> {
    let ns = "gamification:streaks";
    let raw = db
        .query_row(
            "SELECT value FROM key_value WHERE namespace=? AND key=?",
            [ns, key],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let v = raw
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_default();
    let day = Utc::now().date_naive();
    let today = day.to_string();
    let last = &v["lastActiveDate"];
    let current = v["currentStreak"].as_i64().unwrap_or_default();
    if last == &today {
        return Ok(current);
    }
    let extended = last == &day.pred_opt().unwrap().to_string();
    let n = if extended {
        current.saturating_add(1)
    } else {
        1
    };
    let longest = n.max(v["longestStreak"].as_i64().unwrap_or_default());
    let start = if extended {
        v["streakStartDate"].as_str().unwrap_or(&today)
    } else {
        &today
    };
    native::put(
        db,
        ns,
        key,
        &json!({"currentStreak":n,"longestStreak":longest,"lastActiveDate":today,"streakStartDate":start}),
    )?;
    if extended&&!db.query_row("SELECT EXISTS(SELECT 1 FROM xp_audit_log WHERE api_key_id=? AND action='streak_bonus' AND created_at>=date('now'))",[key],|r|r.get::<_,bool>(0))?{
    award(db,key,"streak_bonus",n.saturating_mul(2),json!({"streak":n}))?;
 }
    Ok(n)
}
pub(crate) fn request(
    tx: &mut rusqlite::Transaction<'_>,
    key: &str,
    model: &str,
    provider: &str,
) -> Result<()> {
    let db = tx.savepoint()?;
    let recent:i64=db.query_row("SELECT COALESCE(SUM(xp_earned),0) FROM xp_audit_log WHERE api_key_id=? AND created_at>datetime('now','-60 seconds')",[key],|r|r.get(0))?;
    if recent >= 1000 {
        return Ok(());
    }
    let (total,mean,variance):(f64,f64,f64)=db.query_row("WITH hourly AS (SELECT api_key_id,SUM(xp_earned) AS n FROM xp_audit_log WHERE created_at>datetime('now','-1 hour') GROUP BY +api_key_id)
 SELECT COALESCE(MAX(CASE WHEN api_key_id=? THEN n END),0),COALESCE(AVG(n),0),COALESCE(AVG(n*n)-AVG(n)*AVG(n),0) FROM hourly",[key],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    if variance > 0. && (total - mean) / variance.sqrt() > 3. {
        return Ok(());
    }
    let count = award(
        &db,
        key,
        "request",
        1,
        json!({"model":model,"provider":provider}),
    )?;
    let days = streak(&db, key)?;
    for (threshold, id) in [
        (365, "unstoppable"),
        (30, "monthly-master"),
        (7, "weekly-warrior"),
        (3, "daily-user"),
    ] {
        if days >= threshold {
            unlock(&db, key, id)?;
            break;
        }
    }
    for (threshold, id) in [
        (1, "first-token"),
        (1000, "token-consumer"),
        (10000, "token-machine"),
        (100000, "token-whale"),
    ] {
        if count < threshold {
            break;
        }
        unlock(&db, key, id)?;
    }
    db.commit()?;
    Ok(())
}
fn consume(db: &Connection, key: &str) -> Result<Vec<String>> {
    db.execute_batch(BUFFER)?;
    let mut query = db.prepare("DELETE FROM temp.badge_events WHERE key=? RETURNING event")?;
    Ok(query
        .query_map([key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}
pub(super) fn notifications(app: App, key: Option<&str>) -> Response {
    let Some(key) = key.map(String::from) else {
        return invalid("apiKeyId required");
    };
    let output = async_stream::stream! {
       let mut poll=tokio::time::interval(Duration::from_secs(2));
       let mut heartbeat=tokio::time::interval(Duration::from_secs(15));
       poll.tick().await;
       heartbeat.tick().await;
       loop{
           tokio::select!{
               _=poll.tick()=>{
                   let id=key.clone();
                   let Ok(events)=app.store.run(move|db|consume(db,&id)).await else{break};
                   for event in events{
                       yield Ok::<_,Infallible>(format!("event: badge_unlock\ndata: {event}\n\n"));
                   }
               }
               _=heartbeat.tick()=>yield Ok::<_,Infallible>(format!(": heartbeat {}\n\n",Utc::now().timestamp_millis()))
           }
       }
    };
    (
        native::CORS,
        [
            ("content-type", "text/event-stream"),
            ("cache-control", "no-cache"),
            ("connection", "keep-alive"),
        ],
        Body::from_stream(output),
    )
        .into_response()
}
