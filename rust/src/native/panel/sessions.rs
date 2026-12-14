//! Administration of saved diagnostic sessions. No network capture.
use super::*;
use chrono::{Datelike, Timelike};
fn issue(n: u16, s: &str) -> Result<Response> {
    status(n, relay::error_body(n, s))
}
fn sessions(db: &Connection, id: Option<&str>) -> Result<Vec<Value>> {
    let mut st=db.prepare("SELECT id,name,started_at,ended_at,request_count,profile FROM inspector_sessions WHERE (?1 IS NULL OR id=?1) ORDER BY started_at DESC")?;
    Ok(st.query_map([id],|r|Ok(json!({"id":r.get::<_,String>(0)?,"name":r.get::<_,Option<String>>(1)?,"started_at":r.get::<_,String>(2)?,"ended_at":r.get::<_,Option<String>>(3)?,"request_count":r.get::<_,i64>(4)?,"profile":r.get::<_,Option<String>>(5)?})))?.collect::<rusqlite::Result<_>>()?)
}
fn har(rows: &[Value], name: &str) -> Result<Response> {
    // Export timing and size metadata only. Never expose authorization headers,
    // query strings or bodies from an imported session.
    let entries:Vec<_>=rows.iter().filter(|r|r.is_object()).map(|r|{
 let time=r["totalLatencyMs"].as_u64().unwrap_or_default();let wait=r["upstreamLatencyMs"].as_u64().unwrap_or_default();
 let path=r["path"].as_str().unwrap_or("/").split(['?','#']).next().unwrap_or("/");
 let host=r["host"].as_str().filter(|s|s.bytes().all(|b|b.is_ascii_alphanumeric()||b".:-".contains(&b))).unwrap_or("redacted");
 let mut entry=json!({"startedDateTime":r["timestamp"],"time":time,"request":{"method":r["method"],"url":format!("https://{host}{path}"),"httpVersion":"HTTP/1.1","headers":[],"queryString":[],"cookies":[],"headersSize":-1,"bodySize":r["requestSize"].as_i64().unwrap_or(-1)},"response":{"status":r["status"].as_i64().unwrap_or_default(),"statusText":r["status"].as_str().unwrap_or_default(),"httpVersion":"HTTP/1.1","headers":[],"cookies":[],"content":{"size":r["responseSize"].as_i64().unwrap_or_default(),"mimeType":"application/octet-stream"},"redirectURL":"","headersSize":-1,"bodySize":r["responseSize"].as_i64().unwrap_or(-1)},"cache":{},"timings":{"send":0,"wait":wait,"receive":time.saturating_sub(wait)},"_source":r["source"],"_omniRouteId":r["id"]});
 for key in ["sessionId","agent","detectedKind","annotation"] {
     if let Some(value)=r[key].as_str().filter(|v|!v.is_empty()){
         entry[format!("_{key}")]=json!(value);
     }
 }
 entry
 }).collect();
    let name: String = name
        .chars()
        .take(150)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(([(header::CACHE_CONTROL,"no-store".to_owned()),(header::CONTENT_DISPOSITION,format!("attachment; filename=\"{name}.har\""))],Json(json!({"log":{"version":"1.2","creator":{"name":"OmniRoute Traffic Inspector","version":"3.8.6"},"entries":entries}}))).into_response())
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    if i.path().starts_with("tools/traffic-inspector/requests")
        || i.path() == "tools/traffic-inspector/export.har"
    {
        return buffer(i);
    }
    if i.path() == "settings/codex-wakeups" {
        return wake(db, i);
    }
    let id = i.id();
    if id.is_empty() {
        if i.m == Method::GET {
            return ok(json!({"sessions":sessions(db,None)?}));
        }
        if i.v.get("name").is_some_and(|v| !v.is_string()) {
            return issue(400, "Invalid session name");
        }
        let id = uuid::Uuid::new_v4().to_string();
        let t = now();
        db.execute(
            "INSERT INTO inspector_sessions(id,name,started_at) VALUES(?,?,?)",
            params![id, i.v["name"].as_str(), t],
        )?;
        return status(201, json!({"id":id,"started_at":t}));
    }
    let Some(row) = sessions(db, Some(id))?.pop() else {
        return issue(404, "Session not found");
    };
    if i.m == Method::DELETE {
        db.execute("DELETE FROM inspector_sessions WHERE id=?", [id])?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if i.m == Method::PATCH {
        match i.text("action") {
            "stop" => {
                db.execute(
                    "UPDATE inspector_sessions SET ended_at=? WHERE id=?",
                    params![now(), id],
                )?;
            }
            "rename" if !i.text("name").is_empty() => {
                db.execute(
                    "UPDATE inspector_sessions SET name=? WHERE id=?",
                    params![i.text("name"), id],
                )?;
            }
            "rename" => return issue(400, "name is required for rename action"),
            _ => return issue(400, "Invalid session action"),
        }
        return ok(sessions(db, Some(id))?.pop().unwrap_or_default());
    }
    if i.m == Method::POST {
        let Some(payload) = i.v["payload"]
            .as_str()
            .filter(|s| s.encode_utf16().count() <= 1048576)
        else {
            return issue(400, "Invalid session payload");
        };
        let seq:i64=db.query_row("INSERT INTO inspector_session_requests(session_id,seq,payload) SELECT ?1,coalesce(max(seq),0)+1,?2 FROM inspector_session_requests WHERE session_id=?1 RETURNING seq",params![id,payload],|r|r.get(0))?;
        db.execute(
            "UPDATE inspector_sessions SET request_count=request_count+1 WHERE id=?",
            [id],
        )?;
        if let Ok(v) = serde_json::from_str::<Value>(payload)
            && v.is_object()
        {
            remember(i, id, &v)?
        }
        return status(201, json!({"seq":seq}));
    }
    let requests = rows(
        db,
        "SELECT payload FROM inspector_session_requests WHERE session_id=? ORDER BY seq",
        [id],
    )?
    .into_iter()
    .map(|r| {
        serde_json::from_str::<Value>(r["payload"].as_str().unwrap_or_default())
            .unwrap_or_else(|_| r["payload"].clone())
    })
    .collect::<Vec<_>>();
    if i.path().ends_with("export.har") {
        return har(
            &requests,
            row["name"].as_str().unwrap_or(&format!("session-{id}")),
        );
    }
    ok(json!({"session":row,"requests":requests}))
}
pub(in crate::native) fn next(schedule: &Value) -> Option<String> {
    let t = chrono::Utc::now();
    let run = match schedule["kind"].as_str()? {
        "interval" => {
            t + chrono::Duration::minutes(
                schedule["minutes"]
                    .as_i64()
                    .filter(|n| (5..=10080).contains(n))?,
            )
        }
        "daily" => {
            let tz = schedule["timezone"]
                .as_str()?
                .parse::<chrono_tz::Tz>()
                .ok()?;
            let time =
                chrono::NaiveTime::parse_from_str(schedule["time"].as_str()?, "%H:%M").ok()?;
            let days = schedule["days"].as_array()?;
            if days.is_empty() || days.iter().any(|v| v.as_u64().is_none_or(|n| n > 6)) {
                return None;
            }
            let start = t.with_second(0)?.with_nanosecond(0)?;
            (1..=15 * 1440)
                .map(|n| start + chrono::Duration::minutes(n))
                .find(|d| {
                    let l = d.with_timezone(&tz);
                    l.time() == time && days.contains(&json!(l.weekday().num_days_from_sunday()))
                })?
        }
        _ => return None,
    };
    Some(run.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}
fn decode(mut row: Value) -> Value {
    for k in ["connectionIds", "schedule", "results"] {
        if let Some(s) = row[k].as_str() {
            row[k] = serde_json::from_str(s).unwrap_or_default()
        }
    }
    if row.get("trigger").is_some() && row.get("finishedAt").is_none() {
        row["finishedAt"] = Value::Null
    }
    if row.get("enabled").is_some() {
        if row.get("nextRunAt").is_none() {
            row["nextRunAt"] = Value::Null
        }
        row["enabled"] = json!(row["enabled"] == 1 || row["enabled"] == true)
    }
    row
}
pub(in crate::native) fn save(db: &Connection, app: App, v: Value) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    let res = wake(
        &tx,
        &Input {
            app,
            uri: Uri::from_static("/api/settings/codex-wakeups"),
            params: Params::new(),
            q: Params::new(),
            m: Method::POST,
            v,
        },
    )?;
    if res.status().is_success() {
        tx.commit()?
    }
    Ok(res)
}
fn wake(db: &Connection, i: &Input) -> Result<Response> {
    let tasks = || {
        rows(
            db,
            "SELECT * FROM codex_wakeup_tasks ORDER BY created_at ASC,id ASC",
            [],
        )
        .map(|r| r.into_iter().map(decode).collect::<Vec<_>>())
    };
    if i.m == Method::GET {
        return ok(
            json!({"tasks":tasks()?,"runs":rows(db,"SELECT id,task_id,task_name,trigger_kind AS \"trigger\",status,results,started_at,finished_at,lease_expires_at FROM codex_wakeup_runs ORDER BY started_at DESC,id DESC LIMIT 20",[])?.into_iter().map(decode).collect::<Vec<_>>()}),
        );
    }
    let create = i.text("action") == "create";
    let id = if create {
        uuid::Uuid::new_v4().to_string()
    } else {
        i.text("id").to_owned()
    };
    if !create {
        if !tasks()?.iter().any(|r| r["id"] == id) {
            return issue(404, "Wakeup task not found");
        }
        if db.query_row("SELECT EXISTS(SELECT 1 FROM codex_wakeup_runs WHERE task_id=? AND status='running' AND lease_expires_at>unixepoch()*1000)",[&id],|r|r.get::<_,bool>(0))?{return issue(409,"Wakeup task is running; wait for it to finish")}
        match i.text("action") {
            "delete" => {
                db.execute("DELETE FROM codex_wakeup_tasks WHERE id=?", [&id])?;
                return ok(json!({"ok":true}));
            }
            "update" => {}
            _ => return issue(400, "Invalid wakeup action"),
        }
    }
    if create
        && db.query_row("SELECT COUNT(*) FROM codex_wakeup_tasks", [], |r| {
            r.get::<_, i64>(0)
        })? >= 100
    {
        return issue(409, "Maximum number of wakeup tasks reached");
    }
    let t = &i.v["task"];
    let sched = &t["schedule"];
    let Some(name) = t["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| (1..=80).contains(&s.chars().count()))
    else {
        return issue(400, "Invalid task name");
    };
    let Some(at) = next(sched) else {
        return issue(400, "Invalid schedule");
    };
    let Some(ids) = t["connectionIds"]
        .as_array()
        .filter(|a| (1..=20).contains(&a.len()))
    else {
        return issue(400, "Invalid accounts");
    };
    let Some(enabled) = t["enabled"].as_bool() else {
        return issue(400, "Invalid enabled value");
    };
    let mut seen = BTreeSet::new();
    for a in ids {
        let Some(account) = a.as_str().filter(|s| !s.is_empty() && seen.insert(*s)) else {
            return issue(400, "Accounts must be distinct");
        };
        if (create||enabled)&&!db.query_row("SELECT EXISTS(SELECT 1 FROM provider_connections WHERE id=? AND provider='codex' AND is_active=1 AND auth_type='oauth')",[account],|r|r.get::<_,bool>(0))?{return issue(400,"Choose active Codex OAuth accounts")}
    }
    db.execute("INSERT INTO codex_wakeup_tasks(id,name,connection_ids,schedule,enabled,next_run_at,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7) ON CONFLICT(id) DO UPDATE SET name=?2,connection_ids=?3,schedule=?4,enabled=?5,next_run_at=?6,updated_at=?7",params![id,name,t["connectionIds"].to_string(),sched.to_string(),enabled,enabled.then_some(at),now()])?;
    status(
        if create { 201 } else { 200 },
        json!({"task":tasks()?.into_iter().find(|r|r["id"]==id)}),
    )
}

// Only explicit uploads enter this view. Do not retain bodies, headers or URL parameters.
fn remember(i: &Input, session: &str, v: &Value) -> Result<()> {
    let mut item = json!({"sessionId":session,"id":uuid::Uuid::new_v4().to_string()});
    // Keep the shape of an imported record without retaining its headers or bodies.
    for field in ["requestHeaders", "responseHeaders"] {
        if v[field].is_object() {
            item[field] = json!({});
        }
    }
    for field in ["requestBody", "responseBody"] {
        if v.get(field).is_some() {
            item[field] = Value::Null;
        }
    }
    for k in [
        "timestamp",
        "method",
        "host",
        "path",
        "agent",
        "detectedKind",
        "source",
        "profile",
        "status",
        "requestSize",
        "responseSize",
        "totalLatencyMs",
        "upstreamLatencyMs",
    ] {
        if let Some(s) = v[k].as_str() {
            let s = if k == "path" {
                s.split(['?', '#']).next().unwrap_or("/")
            } else {
                s
            };
            item[k] = json!(s.chars().take(512).collect::<String>())
        } else if v[k].is_number() {
            item[k] = v[k].clone()
        }
    }
    let mut entries = i
        .app
        .diagnostic_requests
        .lock()
        .map_err(|_| anyhow::anyhow!("diagnostic storage unavailable"))?;
    if let Some(id) = v["id"]
        .as_str()
        .filter(|s| uuid::Uuid::parse_str(s).is_ok())
        && !entries.iter().any(|e| e["id"] == id)
    {
        item["id"] = json!(id)
    }
    if entries.len() >= 500 {
        entries.pop_back();
    }
    entries.push_front(item);
    Ok(())
}
fn buffer(i: &Input) -> Result<Response> {
    let mut entries = i
        .app
        .diagnostic_requests
        .lock()
        .map_err(|_| anyhow::anyhow!("diagnostic storage unavailable"))?;
    if i.m == Method::DELETE {
        entries.clear();
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if !i.id().is_empty() {
        let Some(v) = entries.iter_mut().find(|v| v["id"] == i.id()) else {
            return issue(404, "Request not found");
        };
        if i.m == Method::PUT {
            let Some(text) = i.v["annotation"]
                .as_str()
                .filter(|s| s.encode_utf16().count() <= 10000)
            else {
                return issue(400, "Invalid annotation");
            };
            v["annotation"] = json!(text)
        }
        return ok(v.clone());
    }
    let status = i.query("status");
    if !matches!(status, "" | "2xx" | "3xx" | "4xx" | "5xx" | "error")
        || !matches!(i.query("profile"), "" | "all" | "llm" | "custom")
        || !matches!(
            i.query("source"),
            "" | "agent-bridge" | "custom-host" | "http-proxy" | "system-proxy" | "tproxy"
        )
        || (!i.query("sessionId").is_empty()
            && uuid::Uuid::parse_str(i.query("sessionId")).is_err())
    {
        return issue(400, "Invalid query");
    }
    let requests = entries
        .iter()
        .filter(|v| {
            ["host", "agent", "sessionId", "source", "profile"]
                .iter()
                .all(|k| {
                    i.query(k).is_empty()
                        || (*k == "profile" && i.query(k) == "all")
                        || v[*k] == i.query(k)
                })
                && (status.is_empty()
                    || v["status"] == status
                    || v["status"]
                        .as_u64()
                        .is_some_and(|n| format!("{}xx", n / 100) == status))
        })
        .cloned()
        .collect::<Vec<_>>();
    drop(entries);
    if i.path().ends_with("export.har") {
        return har(&requests, "traffic");
    }
    ok(json!({"total":requests.len(),"requests":requests}))
}
