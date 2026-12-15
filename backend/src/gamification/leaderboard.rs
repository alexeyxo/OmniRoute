use super::*;
use std::{convert::Infallible, time::Duration};

fn top(db: &Connection, scope: &str, limit: i64, names: bool) -> Result<Vec<Value>> {
    if names {
        rows(
            db,
            "SELECT l.api_key_id AS apiKeyId,l.scope,l.score,l.updated_at AS updatedAt,CASE WHEN trim(k.name)!='' THEN k.name END AS name FROM leaderboard l LEFT JOIN api_keys k ON l.api_key_id=k.id WHERE l.scope=? ORDER BY l.score DESC,l.api_key_id LIMIT ?",
            params![scope, limit],
        )
    } else {
        native::rows(
            db,
            "SELECT api_key_id,scope,score,updated_at FROM leaderboard WHERE scope=? ORDER BY score DESC,api_key_id LIMIT ?",
            params![scope, limit],
        )
    }
}
pub(super) fn limit(q: &Params, default: f64) -> Option<i64> {
    q.get("limit")
        .map_or(Some(default), |v| v.trim().parse::<f64>().ok())
        .filter(|n| n.fract() == 0. && (1.0..=200.).contains(n))
        .map(|n| n as i64)
}
pub(super) fn report(db: &Connection, q: &Params, key: Option<&str>) -> Result<Response> {
    let scope = param(q, "scope").unwrap_or("global");
    let Some(limit) = limit(q, 50.) else {
        return Ok(invalid("'limit' must be an integer between 1 and 200"));
    };
    let entries = top(db, scope, limit, true)?;
    let (mut rank, mut neighbors) = (Value::Null, Value::Null);
    if let Some(key) = key {
        let score = db
            .query_row(
                "SELECT score FROM leaderboard WHERE scope=? AND api_key_id=?",
                params![scope, key],
                |r| r.get::<_, f64>(0),
            )
            .optional()?;
        let (mut above, mut below) = (vec![], vec![]);
        rank = json!(0);
        if let Some(score) = score {
            rank = json!(db.query_row(
                "SELECT COUNT(*)+1 FROM leaderboard WHERE scope=? AND score>?",
                params![scope, score],
                |r| r.get::<_, i64>(0)
            )?);
            above = native::rows(
                db,
                "SELECT api_key_id,score FROM leaderboard WHERE scope=? AND score>? ORDER BY score ASC LIMIT 5",
                params![scope, score],
            )?;
            above.reverse();
            below = native::rows(
                db,
                "SELECT api_key_id,score FROM leaderboard WHERE scope=? AND score<? ORDER BY score DESC LIMIT 5",
                params![scope, score],
            )?;
        }
        neighbors = json!({"above":above,"below":below});
    }
    Ok(ok(
        json!({"entries":entries,"myRank":rank,"neighbors":neighbors}),
    ))
}
pub(super) fn rotate(db: &Connection, v: &Value) -> Result<Response> {
    let Some(scope @ ("weekly" | "monthly")) = v["scope"].as_str() else {
        return Ok(invalid("Invalid request"));
    };
    let archive = chrono::Utc::now()
        .format(if scope == "weekly" {
            "week_%Y-%m-%d"
        } else {
            "month_%Y-%m"
        })
        .to_string();
    let tx = db.unchecked_transaction()?;
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM leaderboard WHERE scope=?)",
        [&archive],
        |r| r.get::<_, bool>(0),
    )? {
        tx.execute("INSERT INTO leaderboard(api_key_id,scope,score,updated_at) SELECT api_key_id,?,score,updated_at FROM leaderboard WHERE scope=?",params![archive,scope])?;
        tx.execute("DELETE FROM leaderboard WHERE scope=?", [scope])?;
    }
    tx.commit()?;
    Ok(ok(json!({"success":true,"scope":scope})))
}
pub(super) fn stream(app: App, scope: Option<&str>) -> Response {
    let scope = scope
        .filter(|s| matches!(*s, "weekly" | "monthly" | "tokens_shared" | "contributions"))
        .unwrap_or("global")
        .to_owned();
    let output = async_stream::stream! {
       let mut timer=tokio::time::interval(Duration::from_secs(5));
       timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
       let mut heartbeat=tokio::time::interval(Duration::from_secs(15));
       heartbeat.tick().await;
       loop{
           let frame=tokio::select!{
             _=heartbeat.tick()=>format!(": heartbeat {}\n\n",chrono::Utc::now().timestamp_millis()),
             _=timer.tick()=>{
               let id=scope.clone();
               match app.store.run(move|db|top(db,&id,50,false)).await{
                Ok(entries)=>format!("data: {}\n\n",json!({"type":"leaderboard","scope":scope,"entries":entries})),
                Err(_)=>"event: error\ndata: {\"error\":\"Unable to read leaderboard\"}\n\n".into()
               }
             }
           };
           yield Ok::<_,Infallible>(frame);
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
