use super::*;
use std::io::{Read, Seek, SeekFrom};
fn logs(i: &Input) -> Result<Response> {
    let path = env::var_os("APP_LOG_FILE_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            i.app
                .server
                .as_ref()
                .unwrap()
                .data
                .join("logs/application/app.log")
        });
    let mut list = Vec::new();
    if path.is_file() && !path.is_symlink() {
        let mut f = std::fs::File::open(path)?;
        f.seek(SeekFrom::Start(
            f.metadata()?.len().saturating_sub(2 * 1024 * 1024),
        ))?;
        let mut buf = vec![];
        f.take(2097152).read_to_end(&mut buf)?;
        let filter = i
            .query("filter")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        let cutoff = chrono::Utc::now().timestamp_millis() - 3600000;
        for line in buf.split(|b| *b == b'\n') {
            let Ok(mut v) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if !v.is_object() {
                continue;
            }
            if v["timestamp"].is_null() && !v["time"].is_null() {
                v["timestamp"] = v["time"].clone()
            }
            let ts = &v["timestamp"];
            if ts
                .as_i64()
                .or_else(|| {
                    chrono::DateTime::parse_from_rfc3339(ts.as_str()?)
                        .ok()
                        .map(|t| t.timestamp_millis())
                })
                .is_some_and(|t| t < cutoff)
            {
                continue;
            }
            if v["msg"].is_null() {
                v["msg"] = v["message"].clone()
            }
            if v["message"].is_null() {
                v["message"] = v["msg"].clone()
            }
            for k in ["msg", "message", "component", "module"] {
                if let Some(x) = v.get_mut(k)
                    && !x.is_string()
                {
                    *x = x.to_string().into()
                }
            }
            let text = ["component", "module", "msg"]
                .map(|k| v[k].as_str().unwrap_or_default())
                .join(" ")
                .to_lowercase();
            if filter.is_empty() || filter.iter().any(|s| text.contains(s)) {
                list.push(v)
            }
        }
    }
    let limit = i
        .query("limit")
        .parse::<usize>()
        .unwrap_or(500)
        .clamp(1, 2000);
    let mut response = Json(list.split_off(list.len().saturating_sub(limit))).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    Ok(response)
}
fn gateway(db: &Connection) -> Result<Response> {
    let mut active = 0usize;
    let mut healthy = 0;
    let sources = rows(
        db,
        "SELECT id,provider,is_active,test_status,last_error FROM provider_connections",
        [],
    )?;
    let mut connections = Vec::with_capacity(sources.len());
    for r in sources {
        let enabled = r["isActive"] != false;
        let health = if !enabled {
            "disabled"
        } else {
            active += 1;
            if r["testStatus"] == "active" {
                healthy += 1;
                "healthy"
            } else {
                "unknown"
            }
        };
        let failed = r["lastError"].as_str().is_some_and(|s| !s.is_empty());
        connections.push(json!({
            "id":r["id"], "provider":r["provider"], "active":enabled,
            "health":health, "failureState":if failed {"recent_error"} else {"none"}
        }));
    }
    let mut pools = rows(
        db,
        "SELECT id,name,(SELECT count(*) FROM quota_allocations a WHERE a.pool_id=p.id) allocation_count FROM quota_pools p",
        [],
    )?;
    let mut count = 0;
    for p in &mut pools {
        count += p["allocationCount"].as_i64().unwrap_or(0);
        p["connectionIds"] = json!(
            db.prepare("SELECT connection_id FROM quota_pool_connections WHERE pool_id=?")?
                .query_map([p["id"].as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        )
    }
    let mut circuits =
        json!({"open":0,"halfOpen":0,"closed":0,"source":"persisted circuit breaker registry"});
    for c in rows(
        db,
        "SELECT upper(state) state,count(*) n FROM domain_circuit_breakers GROUP BY upper(state)",
        [],
    )? {
        let key = match c["state"].as_str() {
            Some("OPEN") => "open",
            Some("HALF_OPEN") => "halfOpen",
            _ => "closed",
        };
        circuits[key] = c["n"].clone()
    }
    ok(
        json!({"generatedAt":now(),"liveRequestExecuted":false,"gateway":"healthy","catalog":{"available":true},"providers":{"configured":connections.len(),"active":active,"healthy":healthy,"disabled":connections.len()-active,"connections":connections},"pools":{"count":pools.len(),"allocations":count,"items":pools},"quotaMonitoring":{"authoritative":0,"headerBased":0,"configured":0,"unsupported":active,"status":"unknown"},"circuits":circuits,"usage":{"source":"usage_history and call_logs","liveRequestsExecuted":false},"budgets":{"source":"internal governance limits","upstreamQuotaClaims":false}}),
    )
}
fn test_model(db: &Connection, i: &Input) -> Result<Response> {
    let model = i.text("modelId");
    if i.m == Method::PUT
        && (i.v.as_object().is_none_or(|m| m.len() != 1)
            || model.len() > 256
            || !model
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'@')
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/@+-".contains(&b)))
    {
        return status(
            400,
            json!({"error":{"message":"Choose a valid chat model"}}),
        );
    }
    let Some(raw) = db
        .query_row(
            "SELECT coalesce(provider_specific_data,'{}') FROM provider_connections WHERE id=?",
            [i.id()],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return status(404, json!({"error":{"message":"Connection not found"}}));
    };
    let mut v: Value = serde_json::from_str(&raw)?;
    if i.m == Method::GET {
        let prompt = getv(db, "settings", "connectionTestPrompt")?;
        return ok(
            json!({"modelId":v["connectionTestModel"].as_str().unwrap_or_default(),"prompt":prompt.as_str().filter(|p|!p.is_empty()).unwrap_or("What is 1 + 1? Reply with only the number.")}),
        );
    }
    ensure!(v.is_object() || v.is_null(), "Invalid provider data");
    v["connectionTestModel"] = model.into();
    db.execute(
        "UPDATE provider_connections SET provider_specific_data=?,updated_at=? WHERE id=?",
        params![v.to_string(), now(), i.id()],
    )?;
    ok(json!({"modelId":model}))
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "cli-tools/logs" => logs(i),
        "omniroute/status" => gateway(db),
        "settings/transfer/catalog" => {
            let mut items = rows(
                db,
                "SELECT c.id,c.provider,n.name provider_label,c.auth_type,
              c.name,c.display_name,c.email,c.[group],c.is_active FROM provider_connections c
              LEFT JOIN provider_nodes n ON n.id=c.provider ORDER BY c.priority,c.updated_at DESC",
                [],
            )?;
            for item in &mut items {
                item["isActive"] = json!(item["isActive"] != false);
                for k in [
                    "providerLabel",
                    "authType",
                    "name",
                    "displayName",
                    "email",
                    "group",
                ] {
                    item[k] = json!(item[k].as_str().map(str::trim).filter(|s| !s.is_empty()));
                }
            }
            ok(json!({"providerConnections":items}))
        }
        p if p.starts_with("providers/") => test_model(db, i),
        _ => Ok((
            StatusCode::PERMANENT_REDIRECT,
            [(
                header::LOCATION,
                if i.m == Method::POST {
                    "/api/settings/free-proxies/sync"
                } else {
                    "/api/settings/free-proxies"
                },
            )],
        )
            .into_response()),
    }
}
