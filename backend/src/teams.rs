// Billing ownership is a temporal relation, separate from key permissions.
use super::*;
use axum::{
    extract::Query,
    http::{HeaderMap, Method, Uri},
};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{Connection, params};
use std::collections::BTreeMap;
use uuid::Uuid;
mod costs;
mod validate;
type QueryMap = BTreeMap<String, String>;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/teams", get(handle).post(handle))
        .route("/api/teams/{id}", get(handle).patch(handle).delete(handle))
        .route(
            "/api/teams/{id}/members",
            get(handle).put(handle).delete(handle),
        )
        .route("/api/teams/{id}/usage", get(handle))
}
fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn period(s: &str) -> Duration {
    Duration::days(match s {
        "1d" => 1,
        "7d" => 7,
        _ => 30,
    })
}
// Move the existing anchor by whole windows, including backwards when
// shortening a window. div_euclid matches JavaScript floor for negative gaps.
fn align(anchor: DateTime<Utc>, now: DateTime<Utc>, period: Duration) -> DateTime<Utc> {
    let step = period.num_milliseconds();
    let shift = (now.timestamp_millis() - anchor.timestamp_millis()).div_euclid(step) + 1;
    anchor + Duration::milliseconds(shift * step)
}
fn reject(code: u16, msg: &str) -> Response {
    let label = match code {
        400 => "bad_request",
        404 => "model_not_found",
        _ => "",
    };
    (
        StatusCode::from_u16(code).unwrap(),
        Json(json!({"error":{"type":"invalid_request_error","code":label,"message":msg}})),
    )
        .into_response()
}
fn ok(v: Value) -> Response {
    Json(v).into_response()
}
// Team responses distinguish unassigned fields (null) from absent fields.
fn rows(db: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(sql)?;
    Ok(stmt
        .query_map(args, |row| admin::row_value(row, true))?
        .collect::<rusqlite::Result<_>>()?)
}
const SELECT:&str="SELECT id,name,description,status,max_budget_usd AS maxBudgetUsd,budget_duration AS budgetDuration,
 budget_reset_at AS budgetResetAt,created_at AS createdAt,updated_at AS updatedAt,archived_at AS archivedAt FROM teams";
fn find(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(rows(db, &format!("{SELECT} WHERE id=?"), [id])?.pop())
}
fn members(db: &Connection, id: &str) -> Result<Vec<Value>> {
    rows(
        db,
        "SELECT b.api_key_id AS apiKeyId,k.name AS apiKeyName,b.valid_from AS assignedAt
        FROM api_key_billing_team_history b JOIN api_keys k ON k.id=b.api_key_id
        WHERE b.team_id=? AND b.valid_to IS NULL ORDER BY k.name COLLATE NOCASE",
        [id],
    )
}
fn list(db: &Connection, q: &QueryMap) -> Result<Response> {
    let all = q.get("includeArchived").is_some_and(|s| s == "true");
    let teams = rows(
        db,
        &format!("{SELECT} WHERE ? OR status='active' ORDER BY created_at"),
        [all],
    )?;
    let mut out = json!({"teams":teams});
    if q.get("includeKeyOptions").is_some_and(|s| s == "true") {
        out["keyOptions"]=json!(rows(db,"SELECT k.id,k.name,t.id AS teamId,t.name AS teamName FROM api_keys k
            LEFT JOIN api_key_billing_team_history b ON b.api_key_id=k.id AND b.valid_to IS NULL
            LEFT JOIN teams t ON t.id=b.team_id AND t.status='active' ORDER BY k.name COLLATE NOCASE,k.id",[])?);
    }
    Ok(ok(out))
}
fn change(db: &Connection, existing: Option<Value>, body: &Value) -> Result<Response> {
    let new = existing.is_none();
    let old = existing.unwrap_or_default();
    if old["status"] == "archived" {
        return Ok(reject(409, "Archived teams cannot be updated"));
    }
    let name = body
        .get("name")
        .unwrap_or(&old["name"])
        .as_str()
        .unwrap_or_default()
        .trim();
    let description = body
        .get("description")
        .unwrap_or(&old["description"])
        .as_str()
        .unwrap_or_default()
        .trim();
    let amount = body
        .get("maxBudgetUsd")
        .unwrap_or(&old["maxBudgetUsd"])
        .as_f64();
    let duration = body
        .get("budgetDuration")
        .unwrap_or(&old["budgetDuration"])
        .as_str();
    if amount.is_some() != duration.is_some() {
        return Ok(reject(
            400,
            if duration.is_some() {
                "maxBudgetUsd must be greater than zero"
            } else {
                "budgetDuration must be one of 1d, 7d, or 30d"
            },
        ));
    }
    let now = Utc::now();
    let reset = match duration {
        None => None,
        Some(d) => {
            let cadence = period(d);
            let anchor = if let Some(stamp) = old["budgetResetAt"].as_str() {
                DateTime::parse_from_rfc3339(stamp)?.to_utc()
            } else {
                now
            };
            Some(iso(align(anchor, now, cadence)))
        }
    };
    let id = old["id"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM teams WHERE name=? AND id<>?)",
        params![name, id],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(reject(409, "UNIQUE constraint failed: teams.name"));
    }
    let timestamp = iso(now);
    db.execute("INSERT INTO teams(id,name,description,max_budget_usd,budget_duration,budget_reset_at,created_at,updated_at)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?7) ON CONFLICT(id) DO UPDATE SET name=?2,description=?3,max_budget_usd=?4,
        budget_duration=?5,budget_reset_at=?6,updated_at=?7",params![id,name,description,amount,duration,reset,timestamp])?;
    let status = if new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(json!({"team":find(db,&id)?}))).into_response())
}

fn archive(db: &Connection, id: &str) -> Result<Response> {
    let now = iso(Utc::now());
    db.execute(
        "UPDATE api_key_billing_team_history SET valid_to=CASE WHEN valid_from>=?1
        THEN strftime('%Y-%m-%dT%H:%M:%fZ',valid_from,'+0.001 seconds') ELSE ?1 END
        WHERE team_id=?2 AND valid_to IS NULL",
        params![now, id],
    )?;
    db.execute("UPDATE teams SET status='archived',archived_at=?1,updated_at=?1 WHERE id=?2 AND status='active'",params![now,id])?;
    Ok(ok(json!({"team":find(db,id)?})))
}

fn membership(
    db: &Connection,
    team: &Value,
    method: &Method,
    body: &Value,
    q: &QueryMap,
) -> Result<Response> {
    let id = team["id"].as_str().unwrap();
    if method == Method::GET {
        return Ok(ok(json!({"members":members(db,id)?})));
    }
    if method == Method::PUT && team["status"] == "archived" {
        return Ok(reject(409, "Archived teams cannot accept API keys"));
    }
    let data = if method == Method::DELETE {
        json!({"apiKeyId":q.get("apiKeyId")})
    } else {
        body.clone()
    };
    let key = match validate::assignment(&data) {
        Ok(key) => key,
        Err(e) => return Ok(reject(400, &e)),
    };
    let current=rows(db,"SELECT id,api_key_id AS apiKeyId,team_id AS teamId,valid_from AS validFrom,valid_to AS validTo,created_at AS createdAt
        FROM api_key_billing_team_history WHERE api_key_id=? AND valid_to IS NULL",[key])?.pop().unwrap_or_default();
    let removing = method == Method::DELETE;
    if removing {
        if current["teamId"] != id {
            return Ok(reject(404, "Active team assignment not found"));
        }
    } else {
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM api_keys WHERE id=?)",
            [key],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(reject(404, "API key not found"));
        }
        if let Some(expected) = data.get("expectedTeamId")
            && expected != &current["teamId"]
        {
            return Ok(reject(
                409,
                "API key billing team changed concurrently; retry the assignment",
            ));
        }
        if current["teamId"] == id {
            return Ok(ok(json!({"assignment":current})));
        }
    }
    let now = iso(Utc::now());
    let when = db
        .query_row(
            "SELECT max(valid_to) FROM api_key_billing_team_history WHERE api_key_id=?",
            [key],
            |r| r.get::<_, Option<String>>(0),
        )?
        .unwrap_or_default()
        .max(now);
    if let Some(active) = current["id"].as_str() {
        if current["validFrom"]
            .as_str()
            .is_some_and(|s| s >= when.as_str())
        {
            return Ok(reject(
                409,
                if removing {
                    "Unassignment time must be after assignment start"
                } else {
                    "Assignment time must be after the active assignment start"
                },
            ));
        }
        db.execute(
            "UPDATE api_key_billing_team_history SET valid_to=? WHERE id=? AND valid_to IS NULL",
            params![when, active],
        )?;
    }
    if removing {
        return Ok(ok(json!({"success":true})));
    }
    let binding = Uuid::new_v4().to_string();
    db.execute("INSERT INTO api_key_billing_team_history(id,api_key_id,team_id,valid_from,created_at) VALUES(?1,?2,?3,?4,?4)",params![binding,key,id,when])?;
    Ok(ok(
        json!({"assignment":{"id":binding,"apiKeyId":key,"teamId":id,"validFrom":when,"validTo":null,"createdAt":when}}),
    ))
}

async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    method: Method,
    Query(q): Query<QueryMap>,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let mut body = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
    if matches!(method, Method::PATCH | Method::POST)
        && let Err(msg) = validate::change(&mut body, method == Method::POST)
    {
        return reject(400, &msg);
    }
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        let mut parts=uri.path().split('/').skip(3);
        let response=match parts.next(){
            None if method==Method::GET=>list(&tx,&q)?,
            None=>change(&tx,None,&body)?,
            Some(id)=>{
                let Some(mut team)=find(&tx,id)? else{return Ok(reject(404,"Team not found"));};
                match parts.next(){
                    Some("members")=>membership(&tx,&team,&method,&body,&q)?,
                    Some("usage")=>costs::usage(&tx,id,&q)?,
                    _ if method==Method::PATCH=>change(&tx,Some(team),&body)?,
                    _ if method==Method::DELETE=>archive(&tx,id)?,
                    _=>{
                        let budget=costs::budget(&tx,&mut team)?;
                        ok(json!({"team":team,"members":members(&tx,id)?,"budgetStatus":budget}))
                    }
                }
            }
        };
        tx.commit()?;
        Ok(response)
    }).await.unwrap_or_else(internal)
}

pub(super) fn blocked(db: &Connection, id: &str) -> Result<Option<Value>> {
    let Some(mut team) = find(db, id)?.filter(|v| v["status"] == "active") else {
        return Ok(Some(json!({"blockReason":"pricing_unavailable"})));
    };
    let status = costs::budget(db, &mut team)?;
    Ok((status["exceeded"] == true).then_some(status))
}

pub(super) fn denied(budget: &Value, anthropic: bool) -> Response {
    let reason = budget["blockReason"]
        .as_str()
        .unwrap_or("pricing_unavailable");
    let message=match reason {
        "cap_exceeded"=>format!("This API key's team reached its shared usage quota. The soft committed-usage window resets at {}.",budget["resetAtIso"].as_str().unwrap_or_default()),
        "unpriced_usage"=>{
            let models=budget["unpricedModels"].as_array().into_iter().flatten().filter_map(Value::as_str).take(10)
                .filter(|name|name.len()<=256 && name.chars().all(|c|c.is_ascii_alphanumeric() || "_-.:/".contains(c)))
                .collect::<Vec<_>>().join(", ");
            format!("Team usage includes unpriced models with no configured price: {models}. An administrator must configure pricing or explicitly enable UNPRICED_USAGE_BUDGET_POLICY=count_as_zero to continue with unknown costs. This is not a confirmed budget overage.")
        }
        _=>"Team usage accounting or pricing is temporarily unavailable. The budget cannot be verified; retry later or contact an administrator.".to_owned()
    };
    // Public error projection omits the internal team code and reason.
    let result = if anthropic {
        json!({"type":"error","error":{"type":"invalid_request_error","message":message}})
    } else {
        json!({"error":{"type":"invalid_request_error","message":message,"code":"bad_request"}})
    };
    (StatusCode::BAD_REQUEST, Json(result)).into_response()
}
