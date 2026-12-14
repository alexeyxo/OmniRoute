use super::*;
fn invalid(msg: &str) -> Result<Response> {
    Ok(management::denied(StatusCode::BAD_REQUEST, msg))
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "settings/proxies/batch-delete" | "settings/proxies/batch-activate" => batch(db, i),
        "settings/proxies/bulk-import" => import(db, i),
        "settings/free-proxies" | "settings/free-proxies/stats" => free(db, i),
        _ => pool(db, i),
    }
}
fn pool(db: &Connection, i: &Input) -> Result<Response> {
    let field = |k: &str| {
        if i.m == Method::GET {
            i.query(k)
        } else {
            i.text(k)
        }
    };
    let scope = match field("scope") {
        "key" => "account",
        "" => return invalid("scope is required"),
        s @ ("provider" | "account" | "combo" | "global") => s,
        _ => return invalid("Invalid scope"),
    };
    let id = if scope == "global" {
        "__global__"
    } else {
        field("scopeId")
    };
    if scope != "global" && id.is_empty() {
        return invalid("scopeId is required for provider/account/combo/key scope");
    }
    let proxy = field("proxyId");
    let t = now();
    if i.m == Method::PATCH {
        let strategy = field("strategy");
        if !matches!(
            strategy,
            "round-robin" | "sticky" | "latency" | "random" | "session"
        ) {
            return invalid("Invalid rotation strategy");
        }
        let window = i.v["stickyWindowMinutes"].as_i64().unwrap_or(30);
        if !(1..=1440).contains(&window) {
            return invalid("Invalid sticky window");
        }
        db.execute("INSERT INTO proxy_scope_rotation(scope,scope_id,strategy,sticky_window_minutes,updated_at) VALUES(?,?,?,?,?) ON CONFLICT(scope,scope_id) DO UPDATE SET strategy=excluded.strategy,sticky_window_minutes=excluded.sticky_window_minutes,cursor=0,rotated_at=NULL,updated_at=excluded.updated_at",params![scope,id,strategy,window,t])?;
        return ok(json!({"success":true,"strategy":strategy}));
    }
    if i.m == Method::DELETE {
        if proxy.is_empty() {
            return invalid("proxyId is required");
        }
        let n=db.execute("DELETE FROM proxy_assignments WHERE scope=? AND (scope='global' OR scope_id=?) AND proxy_id=?",params![scope,id,proxy])?;
        return ok(json!({"success":true,"removed":n>0}));
    }
    if i.m == Method::PUT {
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM proxy_registry WHERE id=?)",
            [proxy],
            |r| r.get::<_, bool>(0),
        )? {
            return fail(404, "Proxy not found");
        }
        db.execute("INSERT INTO proxy_assignments(proxy_id,scope,scope_id,position,created_at,updated_at)
 SELECT ?1,?2,?3,coalesce(max(position)+1,0),?4,?4 FROM proxy_assignments WHERE scope=?2 AND (scope='global' OR scope_id=?3)
 HAVING count(*) FILTER(WHERE proxy_id=?1)=0",params![proxy,scope,id,t])?;
    }
    let mut members = rows(
        db,
        "SELECT id,proxy_id,scope,scope_id,position,created_at,updated_at FROM proxy_assignments WHERE scope=? AND (scope='global' OR scope_id=?) ORDER BY position,id",
        params![scope, id],
    )?;
    for m in &mut members {
        if scope == "global" {
            m["scopeId"] = Value::Null
        }
    }
    if i.m == Method::PUT {
        return ok(json!({"success":true,"member":members.iter().find(|v|v["proxyId"]==proxy)}));
    }
    let strategy = db
        .query_row(
            "SELECT strategy FROM proxy_scope_rotation WHERE scope=? AND (scope_id=? OR (scope='global' AND scope_id='')) ORDER BY scope_id DESC LIMIT 1",
            params![scope, id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or("round-robin".into());
    if i.path().starts_with("admin/") {
        let mut display = vec![];
        for (n, m) in members.iter().enumerate() {
            let v = rows(
                db,
                "SELECT id,name,type,host,port,username FROM proxy_registry WHERE id=?",
                [m["proxyId"].as_str()],
            )?
            .pop()
            .unwrap_or_default();
            let host = v["host"].as_str().unwrap_or_default();
            let address = format!(
                "{}://{}:{}",
                v["type"].as_str().unwrap_or("http"),
                if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.to_owned()
                },
                v["port"]
            );
            static INSTANCE: LazyLock<String> =
                LazyLock::new(|| uuid::Uuid::new_v4().to_string()[..8].to_owned());
            display.push(json!({"id":v["id"],"name":v["name"],"display":address,"userMasked":v["username"].as_str().filter(|s|!s.is_empty()).map(|_|"***"),"opaque":host.is_empty(),"rank":n+1,"signal":"position","setAside":null,"memberSetAside":[],"transportEvidence":{"failures":0,"crossSuccesses":0,"windowMs":300000},"storeInstance":*INSTANCE}));
        }
        return ok(
            json!({"scope":scope,"strategy":strategy,"rankedBy":"position","processMemory":true,"members":display,"total":display.len()}),
        );
    }
    ok(json!({"members":members,"strategy":strategy,"total":members.len()}))
}
fn batch(db: &Connection, i: &Input) -> Result<Response> {
    let Some(ids) = i.v["ids"]
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= 500 && a.iter().all(Value::is_string))
    else {
        return invalid("Invalid proxy ids");
    };
    let delete = i.path().ends_with("delete");
    let state = i.v["status"].as_str().unwrap_or("active");
    if !matches!(state, "active" | "inactive") {
        return invalid("Invalid status");
    }
    let mut results = vec![];
    let mut count = 0;
    for v in ids {
        let id = v.as_str().unwrap();
        let changed = if delete {
            db.execute("DELETE FROM proxy_registry WHERE id=?", [id])
        } else {
            db.execute(
                "UPDATE proxy_registry SET status=?,updated_at=? WHERE id=?",
                params![state, now(), id],
            )
        };
        match changed{Ok(1)=>{count+=1;results.push(json!({"id":id,"success":true}))},x=>results.push(json!({"id":id,"success":false,"error":if x.is_err(){"Proxy in use"}else{"Proxy not found"}}))}
    }
    let mut v = json!({"results":results,"success":count>0,"failed":ids.len()-count});
    if delete {
        v["deleted"] = count.into()
    } else {
        v["updated"] = count.into();
        v["status"] = state.into()
    }
    ok(v)
}
fn import(db: &Connection, i: &Input) -> Result<Response> {
    let Some(items) = i.v["items"]
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= 500)
    else {
        return invalid("Invalid items");
    };
    let mut results = vec![];
    let mut created = 0;
    for item in items {
        let name = item["name"].as_str().unwrap_or_default().trim();
        let host = item["host"].as_str().unwrap_or_default().trim();
        let port = item["port"].as_u64().unwrap_or_default();
        let kind = item["type"].as_str().unwrap_or("http");
        if name.is_empty()
            || host.is_empty()
            || host.contains(['/', '@', '?', '#'])
            || !(1..=65535).contains(&port)
            || !matches!(kind, "http" | "https" | "socks5" | "socks4")
        {
            return invalid("Invalid proxy");
        }
        let user = item["username"].as_str().unwrap_or_default();
        let found=db.query_row("SELECT id FROM proxy_registry WHERE host=? AND port=? AND type=? AND coalesce(username,'')=? LIMIT 1",params![host,port,kind,user],|r|r.get::<_,String>(0)).optional()?;
        let action = if found.is_none() {
            created += 1;
            "created"
        } else {
            "updated"
        };
        let id = found.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let password = item["password"]
            .as_str()
            .filter(|s| *s != "***")
            .map(|p| i.app.shared.as_ref().unwrap().encode(p))
            .transpose()?;
        db.execute("INSERT INTO proxy_registry(id,name,host,port,type,username,password,region,notes) VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,password=coalesce(excluded.password,password),region=excluded.region,notes=excluded.notes,updated_at=datetime('now')",params![id,name,host,port,kind,user,password,item["region"].as_str(),item["notes"].as_str()])?;
        results.push(json!({"name":name,"id":id,"action":action,"success":true}));
    }
    ok(json!({"created":created,"updated":items.len()-created,"failed":0,"results":results}))
}
fn free(db: &Connection, i: &Input) -> Result<Response> {
    if i.m == Method::DELETE {
        if !i.query("source").is_empty() {
            if !matches!(
                i.query("source"),
                "1proxy" | "proxifly" | "iplocate" | "webshare"
            ) {
                return invalid("Invalid source");
            }
            let n = db.execute(
                "DELETE FROM free_proxies WHERE source=?",
                [i.query("source")],
            )?;
            return ok(json!({"success":true,"deleted":n}));
        }
        if i.query("id").is_empty() {
            return invalid("id or source required");
        }
        if db.execute("DELETE FROM free_proxies WHERE id=?", [i.query("id")])? == 0 {
            return status(
                404,
                json!({"error":{"message":"Proxy not found","type":"not_found"},"requestId":uuid::Uuid::new_v4().to_string()}),
            );
        }
        return ok(json!({"success":true}));
    }
    let (count,pool,avg,last)=db.query_row("SELECT count(*),coalesce(sum(in_pool),0),avg(quality_score),max(updated_at) FROM free_proxies",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,Option<f64>>(2)?,r.get::<_,Option<String>>(3)?)))?;
    let by = rows(
        db,
        "SELECT source,count(*) count,avg(quality_score) avg_quality FROM free_proxies GROUP BY source",
        [],
    )?;
    let stats =
        json!({"total":count,"inPool":pool,"avgQuality":avg,"bySource":by,"lastSyncAt":last});
    if i.path().ends_with("stats") {
        let providers = [
            ("1proxy", "1proxy", true),
            ("proxifly", "Proxifly", true),
            (
                "iplocate",
                "IPLocate",
                env::var_os("IPLOCATE_API_KEY").is_some(),
            ),
            (
                "webshare",
                "Webshare",
                env::var_os("WEBSHARE_API_KEY").is_some(),
            ),
        ]
        .map(|(id, name, enabled)| json!({"id":id,"name":name,"enabled":enabled}));
        return ok(
            json!({"stats":stats,"providers":providers,"autoSync":{"enabled":flags::enabled(db,"FREE_PROXY_AUTO_SYNC",false)?,"intervalMs":1800000}}),
        );
    }
    let offset = i.query("offset").parse::<usize>().unwrap_or(0);
    let limit = i.query("limit").parse::<usize>().unwrap_or(50).min(500);
    let order = match i.query("sortBy") {
        "latency" => "latency_ms ASC",
        "recent" => "updated_at DESC",
        _ => "quality_score DESC",
    };
    let clause = "FROM free_proxies WHERE (?1='' OR instr(','||?1||',',','||source||',')>0) AND (?2='' OR type=?2) AND (?3='' OR country_code=?3) AND coalesce(quality_score,0)>=?4 AND host LIKE '%'||?5||'%' AND (?6=0 OR in_pool=0)";
    let args = params![
        i.query("sources"),
        i.query("protocol"),
        i.query("country"),
        i.query("minQuality").parse::<i64>().unwrap_or(0),
        i.query("search"),
        i.query("onlyNotInPool") == "true"
    ];
    let total = db.query_row(&format!("SELECT count(*) {clause}"), args, |r| {
        r.get::<_, usize>(0)
    })?;
    let mut items = rows(
        db,
        &format!("SELECT * {clause} ORDER BY {order} LIMIT {limit} OFFSET {offset}"),
        args,
    )?;
    for item in &mut items {
        item["inPool"] = (item["inPool"] == 1).into()
    }
    ok(
        json!({"success":true,"data":{"proxies":items,"total":total,"hasMore":offset+limit<total,"stats":stats,"syncErrors":{}}}),
    )
}
