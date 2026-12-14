use super::*;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/settings/proxies/egress", post(probe))
        .route(
            "/api/settings/proxies/operator-egress",
            post(observations::push),
        )
        .route("/api/settings/proxies/auto-test", post(probe))
        .route("/api/settings/free-proxies/{id}/add-to-pool", post(probe))
        .route("/api/settings/free-proxies/bulk-add-to-pool", post(probe))
}
fn traffic(db: &Connection) -> Result<Response> {
    let items = rows(
        db,
        "SELECT t.route_key key,t.proxy_id,t.route_kind kind,p.name,t.started_at,t.updated_at,t.upload_bytes,t.download_bytes,t.attempts,t.known_upload_attempts,t.completed_downloads,t.failed_attempts,t.cancelled_downloads,t.errored_downloads FROM proxy_payload_traffic t LEFT JOIN proxy_registry p ON p.id=t.proxy_id ORDER BY t.route_kind,p.name,t.route_key",
        [],
    )?;
    let sum = |kinds: &[&str]| {
        let mut v = json!({});
        for k in [
            "uploadBytes",
            "downloadBytes",
            "attempts",
            "knownUploadAttempts",
            "completedDownloads",
            "failedAttempts",
            "cancelledDownloads",
            "erroredDownloads",
        ] {
            v[k] = json!(
                items
                    .iter()
                    .filter(|r| kinds.is_empty()
                        || kinds.contains(&r["kind"].as_str().unwrap_or_default()))
                    .map(|x| x[k].as_i64().unwrap_or_default())
                    .sum::<i64>()
            )
        }
        v
    };
    Ok(([(header::CACHE_CONTROL,"no-store")],Json(json!({"items":items,"total":sum(&[]),"proxied":sum(&["registry","legacy"]),"direct":sum(&["direct"]),"unattributed":sum(&["unattributed"]),"measurement":"payload","persistenceIncomplete":false}))).into_response())
}
fn webhook(i: &Input) -> Result<Response> {
    let raw = i.text("url");
    if raw.is_empty() || raw.len() > 2048 {
        return fail(400, "Invalid request");
    }
    let invalid = || ok(json!({"valid":false,"reason":"invalid_url"}));
    let Ok(u) = url::Url::parse(raw) else {
        return invalid();
    };
    if !matches!(u.scheme(), "http" | "https") || u.host().is_none() {
        return invalid();
    }
    let host = u
        .host_str()
        .unwrap()
        .trim_matches(['[', ']'])
        .trim_end_matches('.');
    let blocked = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => match ip.to_canonical() {
            std::net::IpAddr::V4(a) => {
                a.is_private()
                    || a.is_loopback()
                    || a.is_link_local()
                    || a.is_unspecified()
                    || a.is_multicast()
                    || a.is_broadcast()
                    || a.octets()[0] == 0
                    || a.octets()[0] == 100 && (64..128).contains(&a.octets()[1])
            }
            std::net::IpAddr::V6(a) => {
                a.is_unicast_link_local()
                    || a.is_unique_local()
                    || a.is_unspecified()
                    || a.is_loopback()
                    || a.is_multicast()
            }
        },
        Err(_) => {
            host == "localhost"
                || host.ends_with(".localhost")
                || host.ends_with(".local")
                || host.ends_with(".internal")
                || host == "metadata.google"
        }
    };
    if blocked || !u.username().is_empty() || u.password().is_some() {
        ok(json!({"valid":false,"reason":"blocked_private"}))
    } else {
        ok(json!({"valid":true}))
    }
}
fn diagnose(db: &Connection) -> Result<Response> {
    let end = chrono::Utc::now();
    let start =
        (end - chrono::Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let connections = rows(
        db,
        "SELECT c.id connection_id,c.provider,c.name,(SELECT egress_ip FROM proxy_logs WHERE connection_id=c.id AND timestamp>=? AND egress_ip IS NOT NULL ORDER BY timestamp DESC LIMIT 1) egress_ip FROM provider_connections c WHERE c.is_active=1",
        [&start],
    )?;
    let mut ips: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    let mut groups: BTreeMap<(&str, &str), Vec<&Value>> = BTreeMap::new();
    for row in &connections {
        if let Some(ip) = row["egressIp"].as_str() {
            ips.entry(ip).or_default().push(&row["connectionId"]);
            groups
                .entry((row["provider"].as_str().unwrap_or_default(), ip))
                .or_default()
                .push(&row["connectionId"]);
        }
    }
    let shared = groups
        .iter()
        .filter(|(_, a)| a.len() > 1)
        .map(|((provider, ip), ids)| json!({"provider":provider,"egressIp":ip,"connectionIds":ids}))
        .collect::<Vec<_>>();
    ok(
        json!({"connections":connections,"byEgressIp":ips,"sharedWithinRotationGroup":shared,"summary":{"windowStart":start,"windowEnd":end.to_rfc3339_opts(chrono::SecondsFormat::Millis,true),"distinctEgressIps":ips.len(),"sharingByRotationGroup":shared,"maxAccountsSharingOneIp":ips.values().map(Vec::len).max().unwrap_or_default()}}),
    )
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "webhooks/validate-url" => return webhook(i),
        "settings/proxies/traffic" => return traffic(db),
        "settings/proxies/egress" => return diagnose(db),
        _ => (),
    }
    let enabled = flags::disabled_by_default(db, "PROXY_POOL_EGRESS_OBSERVATION")?;
    if i.path().ends_with("uniform-egress") {
        let name = i.query("provider").trim();
        let hours =
            i.q.get("hours")
                .map_or(1, |s| s.parse::<u32>().unwrap_or_default());
        if name.is_empty() || name.len() > 256 || !(1..=24).contains(&hours) {
            return Ok(bad("Invalid query parameters"));
        }
        if !enabled {
            return ok(Value::Null);
        }
        let list = rows(
            db,
            "SELECT egress_ip,count(*) n,count(upstream_status) measured,sum(CASE WHEN upstream_status BETWEEN 500 AND 599 THEN 1 ELSE 0 END) errors FROM proxy_logs WHERE provider=? AND unixepoch(timestamp)>=unixepoch()-?*3600 GROUP BY egress_ip",
            params![name, hours],
        )?;
        if list.is_empty() {
            return ok(Value::Null);
        }
        let sum = |k: &str| {
            list.iter()
                .map(|x| x[k].as_i64().unwrap_or_default())
                .sum::<i64>()
        };
        let measured = sum("measured");
        let eligible = list
            .iter()
            .filter(|x| x["egressIp"].is_string() && x["n"].as_i64().unwrap_or(0) >= 5)
            .collect::<Vec<_>>();
        let n = eligible.len();
        let affected = eligible
            .iter()
            .filter(|x| x["errors"].as_f64().unwrap_or(0.) >= 0.3 * x["n"].as_f64().unwrap_or(0.))
            .count();
        return ok(
            json!({"provider":name,"windowHours":hours,"attempts":sum("n"),"measured":measured,"exitsTouched":list.iter().filter(|x|x["egressIp"].is_string()).count(),"uniform":n>=2&&affected*2>n,"state":if measured==0{"unmeasured"}else{"measured"},"exitsWithTraffic":n,"affectedExits":affected,"share5xx":if measured==0{0.}else{sum("errors")as f64/measured as f64}}),
        );
    }
    let scope = match i.query("scope") {
        "key" => "account",
        "" if i.path().ends_with("member-egress") => "global",
        s => s,
    };
    let id = if scope == "global" {
        ""
    } else {
        i.query("scopeId")
    };
    if !matches!(scope, "global" | "provider" | "account" | "combo")
        || scope != "global" && id.is_empty()
    {
        return Ok(bad("Invalid scope"));
    }
    if !enabled {
        return ok(Value::Null);
    }
    if i.path().ends_with("member-egress") {
        let mut members = rows(
            db,
            "SELECT r.host,r.port,l.egress_ip,l.timestamp AS 'at',CASE WHEN l.timestamp IS NOT NULL THEN 'observed' END AS source FROM proxy_assignments a JOIN proxy_registry r ON r.id=a.proxy_id LEFT JOIN proxy_logs l ON l.id=(SELECT id FROM proxy_logs WHERE proxy_host=r.host AND proxy_port=r.port AND egress_ip IS NOT NULL AND unixepoch(timestamp)>=unixepoch()-86400 ORDER BY timestamp DESC LIMIT 1) WHERE a.scope=? AND (a.scope='global' OR a.scope_id=?) ORDER BY a.position,a.created_at,a.id",
            params![scope, id],
        )?;
        observations::merge(db, &mut members)?;
        return ok(json!({"members":members,"windowHours":24}));
    }
    let mut out=rows(db,"WITH x AS (SELECT l.connection_id,l.egress_ip,l.status FROM proxy_logs l JOIN proxy_registry r ON r.host=l.proxy_host AND r.port=l.proxy_port JOIN proxy_assignments a ON a.proxy_id=r.id WHERE a.scope=? AND (a.scope='global' OR a.scope_id=?) AND unixepoch(l.timestamp)>=unixepoch()-86400 AND l.connection_id IS NOT NULL AND l.egress_ip IS NOT NULL) SELECT count(distinct connection_id) connections,count(distinct egress_ip) distinct_exits,coalesce((SELECT count(distinct connection_id) FROM x GROUP BY egress_ip ORDER BY 1 DESC LIMIT 1),0) max_connections_on_one_exit,count(*) FILTER(WHERE status='error') total FROM x",params![scope,id])?.pop().unwrap();
    out["failures"] = json!({"total":out.as_object_mut().unwrap().remove("total")});
    out["windowHours"] = 24.into();
    ok(out)
}
async fn probe(
    State(app): State<App>,
    h: HeaderMap,
    uri: Uri,
    Path(params): Path<Params>,
    b: Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return management::denied(StatusCode::UNAUTHORIZED, "Authentication required");
    }
    let v = serde_json::from_slice::<Value>(&b).unwrap_or_default();
    run(app, uri.path(), params, v)
        .await
        .unwrap_or_else(internal)
}
async fn run(app: App, path: &str, p: Params, v: Value) -> Result<Response> {
    let free = path.contains("free-proxies");
    let single = p.contains_key("id");
    let mut ids = vec![];
    if let Some(id) = p.get("id") {
        ids.push(id.clone())
    } else if let Some(a) = v.get("ids") {
        let Some(a) = a
            .as_array()
            .filter(|a| a.len() <= 500 && a.iter().all(Value::is_string))
        else {
            return fail(400, "Invalid request");
        };
        ids.extend(a.iter().map(|s| s.as_str().unwrap().to_owned()))
    } else if free {
        return fail(400, "Invalid request");
    }
    if free
        && !single
        && (ids.is_empty() || ids.len() > 100 || ids.iter().any(|id| !validation::valid_uuid(id)))
    {
        return fail(400, "Invalid request");
    }
    let all = !free && !v.as_object().is_some_and(|o| o.contains_key("ids"));
    let list=app.store.run(move|db|{
 if free{return ids.iter().map(|id|Ok(rows(db,"SELECT id,source,host,port,type,in_pool,pool_proxy_id FROM free_proxies WHERE id=?",[id])?.pop().unwrap_or_else(||json!({"id":id})))).collect()}
 Ok(rows(db,"SELECT id,host,port,type FROM proxy_registry",[])?.into_iter().filter(|x|all||ids.iter().any(|id|x["id"]==*id)).collect::<Vec<_>>())
 }).await?;
    let mut results = vec![];
    let mut count = 0;
    let mut removed = 0;
    for row in list {
        let id = row["id"].as_str().unwrap_or_default().to_owned();
        if free && row["host"].is_null() {
            if single {
                return Ok(management::denied(
                    StatusCode::NOT_FOUND,
                    "Free proxy not found",
                ));
            }
            results.push(json!({"id":id,"success":false,"error":"Not found"}));
            continue;
        }
        if free && row["inPool"] == 1 {
            let mut r = json!({"success":true,"poolProxyId":row["poolProxyId"]});
            if single {
                r["alreadyInPool"] = true.into();
                return ok(r);
            }
            r["id"] = json!(id);
            results.push(r);
            count += 1;
            continue;
        }
        let spec = if free {
            json!({"proxy":row})
        } else {
            json!({"proxyId":id})
        };
        let res = egress::test_proxy(State(app.clone()), Json(spec)).await;
        let test: Value =
            serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 65536).await?)?;
        let alive = test["success"] == true;
        if alive {
            count += 1
        }
        if free {
            if !alive {
                if single {
                    return status(
                        422,
                        json!({"success":false,"error":"Proxy test failed","latencyMs":test["latencyMs"]}),
                    );
                }
                results.push(json!({"id":id,"success":false,"error":"Test failed"}));
                continue;
            }
            let entry = row.clone();
            let proxy=app.store.run(move|db|{
 let tx=db.unchecked_transaction()?;let new_id=uuid::Uuid::new_v4().to_string();
 let name=format!("[{}] {}:{}",entry["source"].as_str().unwrap_or_default(),entry["host"].as_str().unwrap_or_default(),entry["port"]);
 let n=tx.execute("INSERT INTO proxy_registry(id,name,type,host,port,source) SELECT ?,?,type,host,port,source FROM free_proxies WHERE id=? AND host=? AND port=? AND in_pool=0",params![new_id,name,entry["id"].as_str(),entry["host"].as_str(),entry["port"].as_i64()])?;
 if n==1{tx.execute("UPDATE free_proxies SET in_pool=1,pool_proxy_id=?,updated_at=? WHERE id=?",params![new_id,now(),entry["id"].as_str()])?;}
 let saved:String=tx.query_row("SELECT pool_proxy_id FROM free_proxies WHERE id=?",[entry["id"].as_str()],|r|r.get(0))?;tx.commit()?;Ok(saved)
 }).await?;
            if single {
                return ok(
                    json!({"success":true,"poolProxyId":proxy,"latencyMs":test["latencyMs"]}),
                );
            }
            results.push(json!({"success":true,"id":id,"poolProxyId":proxy}))
        } else {
            let mut r = json!({"proxyId":id,"host":row["host"],"port":row["port"],"alive":alive,"latencyMs":test["latencyMs"]});
            if !alive {
                r["error"] = test["error"].clone();
                if v["autoRemove"] == true
                    && path.ends_with("/auto-test")
                    && test["error"] == "Proxy connection failed"
                {
                    removed += app
                        .store
                        .run(move |db| {
                            Ok(db
                                .execute(
                                    "DELETE FROM proxy_registry WHERE id=? AND host=? AND port=?",
                                    params![id, row["host"].as_str(), row["port"].as_i64()],
                                )
                                .unwrap_or(0))
                        })
                        .await?;
                }
            }
            results.push(r)
        }
    }
    let n = results.len();
    if free {
        return ok(json!({"succeeded":count,"failed":n-count,"results":results}));
    }
    if path.ends_with("egress") {
        return ok(json!({"validated":n,"alive":count,"dead":n-count,"report":results}));
    }
    if n == 0 {
        return ok(json!({"results":[],"removed":[]}));
    }
    ok(json!({"tested":n,"alive":count,"dead":n-count,"removed":removed,"results":results}))
}
