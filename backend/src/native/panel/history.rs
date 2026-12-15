use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

fn ttl(s: &str) -> Option<i64> {
    if !s.is_ascii() || !(2..=8).contains(&s.len()) || s.starts_with('0') {
        return None;
    }
    let (n, u) = s.split_at(s.len() - 1);
    if !n.bytes().all(|x| x.is_ascii_digit()) {
        return None;
    }
    let seconds = n.parse::<i64>().ok()?
        * match u {
            "s" => 1,
            "m" => 60,
            "h" => 3600,
            "d" => 86400,
            _ => return None,
        };
    (seconds <= 365 * 86400).then_some(seconds)
}
fn token_view(db: &Connection, id: &str) -> Result<Vec<Value>> {
    let mut stmt=db.prepare("SELECT id,name,sync_api_key_id,issued_by,expires_at,revoked_at,last_used_at,created_at,updated_at FROM sync_tokens WHERE ?1='' OR id=?1 ORDER BY created_at DESC")?;
    Ok(stmt.query_map([id],|r|Ok(json!({"id":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?,"syncApiKeyId":r.get::<_,Option<String>>(2)?,"issuedBy":r.get::<_,Option<String>>(3)?,"expiresAt":r.get::<_,Option<String>>(4)?,"revokedAt":r.get::<_,Option<String>>(5)?,"lastUsedAt":r.get::<_,Option<String>>(6)?,"createdAt":r.get::<_,String>(7)?,"updatedAt":r.get::<_,String>(8)?})))?.collect::<rusqlite::Result<_>>()?)
}
fn tokens(db: &Connection, i: &Input) -> Result<Response> {
    match i.m {
        Method::GET => {
            let v = token_view(db, "")?;
            ok(json!({"tokens":v,"total":v.len()}))
        }
        Method::DELETE => {
            if db.execute("UPDATE sync_tokens SET revoked_at=coalesce(revoked_at,?1),updated_at=?1 WHERE id=?2",params![now(),i.id()])?==0{return Ok(management::denied(StatusCode::NOT_FOUND,"Sync token not found"))}
            ok(
                json!({"message":"Sync token revoked successfully","syncToken":token_view(db,i.id())?.pop()}),
            )
        }
        _ => {
            let name = i.text("name");
            if name.is_empty() || name.encode_utf16().count() > 200 {
                return fail(400, "Name is required");
            }
            let Some(seconds) =
                i.v.get("ttl")
                    .map_or(Some(30 * 86400), |_| ttl(i.text("ttl")))
            else {
                return fail(
                    400,
                    "ttl must be a duration like 30d, 12h or 90m, at most 365d",
                );
            };
            let exp = (chrono::Utc::now() + chrono::Duration::seconds(seconds))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let id = uuid::Uuid::new_v4().to_string();
            let token = format!(
                "osync_{}",
                URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
            );
            db.execute("INSERT INTO sync_tokens(id,name,token_hash,issued_by,expires_at,created_at,updated_at) VALUES(?1,?2,?3,'session',?4,?5,?5)",params![id,name,hex::encode(Sha256::digest(&token)),exp,now()])?;
            status(
                201,
                json!({"token":token,"syncToken":token_view(db,&id)?.pop()}),
            )
        }
    }
}
fn cache(db: &Connection, i: &Input) -> Result<Response> {
    let p = i.query("provider");
    let id = i.query("toolCallId");
    if i.m == Method::DELETE {
        if !id.is_empty() {
            let n = db.execute("DELETE FROM reasoning_cache WHERE tool_call_id=?", [id])?;
            return ok(json!({"ok":true,"cleared":n,"scope":"toolCallId","toolCallId":id}));
        }
        let n = db.execute(
            "DELETE FROM reasoning_cache WHERE ?1='' OR provider=?1",
            [p],
        )?;
        return ok(if p.is_empty() {
            json!({"ok":true,"cleared":n,"scope":"all"})
        } else {
            json!({"ok":true,"cleared":n,"scope":"provider","provider":p})
        });
    }
    let active = "(CASE WHEN typeof(expires_at)='text' AND expires_at GLOB '*[^0-9]*' THEN unixepoch(expires_at) ELSE CAST(expires_at AS INTEGER) END)";
    let mut stats = json!({"memoryEntries":0,"hits":0,"misses":0,"replays":0,"replayRate":"0.0%","byModel":{},"byProvider":{},"oldestEntry":null,"newestEntry":null});
    let totals=rows(db,&format!("SELECT count(*) n,coalesce(sum(char_count),0) chars,min(created_at) oldest,max(created_at) newest FROM reasoning_cache WHERE {active}>unixepoch()"),[])?.remove(0);
    for (k, v) in [
        ("dbEntries", "n"),
        ("totalEntries", "n"),
        ("totalChars", "chars"),
        ("oldestEntry", "oldest"),
        ("newestEntry", "newest"),
    ] {
        stats[k] = totals[v].clone()
    }
    for (key, col) in [("byModel", "model"), ("byProvider", "provider")] {
        for r in rows(
            db,
            &format!(
                "SELECT {col} label,count(*) n,sum(char_count) chars FROM reasoning_cache WHERE {active}>unixepoch() GROUP BY {col}"
            ),
            [],
        )? {
            stats[key][r["label"].as_str().unwrap_or_default()] =
                json!({"entries":r["n"],"chars":r["chars"]});
        }
    }
    let entries = rows(
        db,
        &format!(
            "SELECT tool_call_id,provider,model,reasoning,char_count,created_at,strftime('%Y-%m-%dT%H:%M:%fZ',{active},'unixepoch') expires_at FROM reasoning_cache WHERE {active}>unixepoch() AND (?1='' OR provider=?1) AND (?2='' OR model=?2) ORDER BY created_at DESC LIMIT ?3 OFFSET ?4"
        ),
        params![
            p,
            i.query("model"),
            i.query("limit").parse::<i32>().unwrap_or(50).clamp(1, 200),
            i.query("offset").parse::<u32>().unwrap_or(0)
        ],
    )?;
    ok(json!({"stats":stats,"entries":entries}))
}
fn probes(db: &Connection, i: &Input) -> Result<Response> {
    if i.m == Method::DELETE {
        let invalid = || {
            status(
                400,
                json!({"error":{"message":"Invalid model capability probe targets","type":"invalid_request_error","code":"bad_request"}}),
            )
        };
        if !i.v.is_object() || i.v.as_object().unwrap().keys().any(|k| k != "targets") {
            return invalid();
        }
        if let Some(t) = i.v.get("targets") {
            let Some(a) = t.as_array().filter(|a| (1..=100).contains(&a.len())) else {
                return invalid();
            };
            for v in a {
                let (Some(c), Some(m)) = (v["connectionId"].as_str(), v["model"].as_str()) else {
                    return invalid();
                };
                if c.trim().is_empty() || m.trim().is_empty() {
                    return invalid();
                }
                db.execute(
                    "DELETE FROM model_capability_probes WHERE connection_id=? AND model=?",
                    params![c.trim(), m.trim()],
                )?;
            }
        } else {
            db.execute("DELETE FROM model_capability_probes", [])?;
        }
        return ok(json!({"ok":true}));
    }
    let mut values = BTreeMap::new();
    for r in rows(
        db,
        "SELECT p.* FROM model_capability_probes p JOIN provider_connections c ON c.id=p.connection_id WHERE c.is_active=1 AND p.probed_at>?",
        [chrono::Utc::now().timestamp_millis() - 604800000],
    )? {
        let item = values
            .entry((r["connectionId"].to_string(), r["model"].to_string()))
            .or_insert_with(
                || json!({"connectionId":r["connectionId"],"model":r["model"],"capabilities":{}}),
            );
        item["capabilities"][r["capability"].as_str().unwrap_or_default()] =
            json!({"verdict":r["verdict"],"probedAt":r["probedAt"]});
    }
    ok(json!({"results":values.into_values().collect::<Vec<_>>()}))
}
fn tasks(db: &Connection, i: &Input) -> Result<Response> {
    let limit = i.query("limit").parse::<u32>().unwrap_or(100).min(500);
    let offset = i.query("offset").parse::<u32>().unwrap_or(0);
    let (from, to, skill, state) = (
        i.query("from"),
        i.query("to"),
        i.query("skill"),
        i.query("state"),
    );
    if limit == 0
        || !matches!(
            state,
            "" | "submitted" | "working" | "completed" | "failed" | "cancelled"
        )
        || [from, to]
            .iter()
            .any(|x| !x.is_empty() && chrono::DateTime::parse_from_rfc3339(x).is_err())
        || ["limit", "offset"]
            .iter()
            .any(|x| i.q.get(*x).is_some_and(|v| v.parse::<u32>().is_err()))
    {
        return fail(400, "Invalid history query");
    }
    let filter = "FROM a2a_tasks WHERE (?1='' OR created_at>=?1) AND (?2='' OR created_at<=?2) AND (?3='' OR skill_id=?3) AND (?4='' OR state=?4)";
    let total: i64 = db.query_row(
        &format!("SELECT count(*) {filter}"),
        params![from, to, skill, state],
        |r| r.get(0),
    )?;
    let tasks=rows(db,&format!("SELECT id,state,skill_id skill,created_at,updated_at,completed_at {filter} ORDER BY created_at DESC LIMIT ?5 OFFSET ?6"),params![from,to,skill,state,limit,offset])?.into_iter().map(|r|json!({"id":r["id"],"state":r["state"],"skill":r["skill"],"createdAt":r["createdAt"],"updatedAt":r["updatedAt"],"completedAt":r["completedAt"]})).collect::<Vec<_>>();
    ok(json!({"tasks":tasks,"total":total,"limit":limit,"offset":offset}))
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "cache/reasoning" => cache(db, i),
        "a2a/tasks/history" => tasks(db, i),
        "models/probe" => probes(db, i),
        "analytics/auto-routing" => {
            let filter =
                "FROM call_logs WHERE requested_model='auto' OR requested_model LIKE 'auto/%'";
            let mut variants = json!({});
            let mut total = 0;
            for v in rows(
                db,
                &format!(
                    "SELECT CASE WHEN requested_model='auto' THEN 'default' ELSE substr(requested_model,6) END variant,count(*) n {filter} GROUP BY variant"
                ),
                [],
            )? {
                total += v["n"].as_i64().unwrap_or(0);
                variants[v["variant"].as_str().unwrap_or_default()] = v["n"].clone();
            }
            let top = rows(
                db,
                &format!(
                    "SELECT provider,count(*) count {filter} GROUP BY provider ORDER BY count DESC LIMIT 10"
                ),
                [],
            )?;
            ok(json!({"totalRequests":total,"variantBreakdown":variants,"topProviders":top}))
        }
        p if p.starts_with("sync/") => tokens(db, i),
        p if p.starts_with("webhooks/") => {
            if !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM webhooks WHERE id=?)",
                [i.id()],
                |r| r.get::<_, bool>(0),
            )? {
                return fail(404, "Webhook not found");
            }
            ok(
                json!({"deliveries":rows(db,"SELECT * FROM webhook_deliveries WHERE webhook_id=? ORDER BY created_at DESC LIMIT ?",params![i.id(),i.query("limit").parse::<u32>().unwrap_or(20).clamp(1,100)])?}),
            )
        }
        _ => {
            let Some(row) = rows(db, "SELECT * FROM call_logs WHERE id=?", [i.id()])?.pop() else {
                return fail(404, "Not found");
            };
            let mut v = crate::reports::calls::load_detail(db, &row, i.id())?;
            let previous = v["requestBody"]["previous_response_id"]
                .as_str()
                .map(str::to_owned);
            let parent = if let Some(prev) = &previous {
                db.query_row("SELECT id FROM call_logs WHERE api_key_id IS ? AND CASE WHEN json_valid(response_body) THEN json_extract(response_body,'$.id') END=? ORDER BY timestamp DESC LIMIT 1",params![row["apiKeyId"].as_str(),prev],|r|r.get::<_,String>(0)).optional()?
            } else {
                None
            };
            v["previousResponseId"] = json!(previous);
            v["parentLogId"] = json!(parent);
            ok(v)
        }
    }
}
