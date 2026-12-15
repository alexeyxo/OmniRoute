use super::*;

fn read(db: &Connection, id: Option<&str>, limit: i64, offset: i64) -> Result<Vec<Value>> {
    let mut pools=rows(db,"SELECT id,connection_id,name,coalesce(nullif(group_id,''),'group-demo') group_id,
        created_at,borrow_mode,member_breakdown FROM quota_pools WHERE ?1 IS NULL OR id=?1 ORDER BY created_at LIMIT ?2 OFFSET ?3",params![id,limit,offset])?;
    if pools.is_empty() {
        return Ok(pools);
    }
    let ids = json!(pools.iter().map(|p| &p["id"]).collect::<Vec<_>>()).to_string();
    let mut members: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in rows(
        db,
        "SELECT pool_id,connection_id FROM quota_pool_connections WHERE pool_id IN (SELECT value FROM json_each(?)) ORDER BY created_at,rowid",
        [&ids],
    )? {
        members
            .entry(row["poolId"].as_str().unwrap().to_owned())
            .or_default()
            .push(row["connectionId"].clone());
    }
    let mut allocations: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for mut a in rows(
        db,
        "SELECT pool_id,api_key_id,weight,cap_value,cap_unit,policy,nullif(lending_percent,0) lending_percent,lending_until FROM quota_allocations WHERE pool_id IN (SELECT value FROM json_each(?))",
        [&ids],
    )? {
        let key = a.as_object_mut().unwrap().remove("poolId").unwrap();
        allocations
            .entry(key.as_str().unwrap().to_owned())
            .or_default()
            .push(a);
    }
    for p in &mut pools {
        let id = p["id"].as_str().unwrap().to_owned();
        p["connectionIds"] = Value::Array(
            members
                .remove(&id)
                .unwrap_or_else(|| vec![p["connectionId"].clone()]),
        );
        p["allocations"] = Value::Array(allocations.remove(&id).unwrap_or_default());
        p["memberBreakdown"] = json!(p["memberBreakdown"] == 1);
    }
    Ok(pools)
}
pub(super) fn find(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(read(db, Some(id), 1, 0)?.pop())
}
fn list(db: &Connection, q: &QueryMap) -> Result<Response> {
    let n = |k: &str| {
        q.get(k)
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0)
    };
    let (limit, offset) = if n("limit") > 0 {
        (n("limit"), n("offset"))
    } else {
        (-1, 0)
    };
    let total = db.query_row("SELECT count(*) FROM quota_pools", [], |r| {
        r.get::<_, i64>(0)
    })?;
    Ok(ok(
        json!({"pools":read(db,None,limit,offset)?,"total":total}),
    ))
}
type AllocationFields<'a> = (Option<f64>, Option<f64>, &'a Value, &'a Value);
fn fingerprint(a: &Value) -> BTreeMap<&str, AllocationFields<'_>> {
    a.as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            (
                v["apiKeyId"].as_str().unwrap(),
                (
                    v["weight"].as_f64(),
                    v["capValue"].as_f64(),
                    &v["capUnit"],
                    &v["policy"],
                ),
            )
        })
        .collect()
}
fn set(a: &Value) -> BTreeSet<&str> {
    a.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}
fn changed(old: &Value, body: &Value) -> bool {
    let prev = &old["connectionIds"];
    let next = &body["connectionIds"];
    prev.as_array().map(Vec::len) != next.as_array().map(Vec::len)
        || set(prev) != set(next)
        || (body.get("borrowMode").is_some() && old["borrowMode"] != body["borrowMode"])
        || fingerprint(&old["allocations"]) != fingerprint(&body["allocations"])
}
fn exclusive(db: &Connection, id: &str, old: &Value, body: &Value) -> Result<()> {
    let Some(exclusive) = body["exclusive"].as_bool() else {
        return Ok(());
    };
    let next = fingerprint(&body["allocations"]);
    let prev = fingerprint(&old["allocations"]);
    for key in prev.keys().chain(next.keys()).collect::<BTreeSet<_>>() {
        let allowed: Option<String> = db
            .query_row(
                "SELECT allowed_quotas FROM api_keys WHERE id=?",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        let Some(mut quotas) = allowed.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        else {
            continue;
        };
        if exclusive && next.contains_key(key) {
            if quotas.iter().any(|s| s == id) {
                continue;
            }
            quotas.push(id.to_owned());
        } else {
            quotas.retain(|s| s != id)
        }
        db.execute(
            "UPDATE api_keys SET allowed_quotas=? WHERE id=?",
            params![json!(quotas).to_string(), key],
        )?;
    }
    Ok(())
}
fn remove(db: &Connection, r: &RequestData) -> Result<Response> {
    let id = &r.id;
    combos::remove(db, id)?;
    for table in [
        "quota_pool_connections",
        "quota_schedules",
        "quota_allocations",
        "quota_allocation_model_caps",
    ] {
        db.execute(&format!("DELETE FROM {table} WHERE pool_id=?"), [id])?;
    }
    db.execute("UPDATE api_keys SET allowed_quotas=(SELECT json_group_array(value) FROM json_each(allowed_quotas) WHERE value!=?1)
      WHERE json_valid(allowed_quotas) AND EXISTS(SELECT 1 FROM json_each(allowed_quotas) WHERE value=?1)",[id])?;
    db.execute("DELETE FROM quota_pools WHERE id=?", [id])?;
    r.audit(db, "quota.pool.deleted", id, json!({}))?;
    Ok(empty())
}
fn write(db: &Connection, id: &str, old: &Value, body: &Value) -> Result<()> {
    if old.is_null() {
        db.execute(
            "INSERT INTO quota_pools(id,connection_id,name,group_id,created_at,borrow_mode)
            VALUES(?,?,?,coalesce(nullif(?,''),'group-demo'),?,coalesce(?,'saturation'))",
            params![
                id,
                body["connectionIds"][0].as_str(),
                body["name"].as_str(),
                body["groupId"].as_str(),
                now(),
                body["borrowMode"].as_str()
            ],
        )?;
    } else {
        if body.get("groupId").is_some() || body.get("connectionIds").is_some() {
            combos::remove(db, id)?
        }
        db.execute(
            "UPDATE quota_pools SET name=coalesce(?,name),group_id=coalesce(?,group_id),
            borrow_mode=coalesce(?,borrow_mode),member_breakdown=coalesce(?,member_breakdown),
            connection_id=coalesce(?,connection_id) WHERE id=?",
            params![
                body["name"].as_str(),
                body["groupId"].as_str(),
                body["borrowMode"].as_str(),
                body["memberBreakdown"].as_bool(),
                body["connectionIds"][0].as_str(),
                id
            ],
        )?;
    }
    if let Some(members) = body["connectionIds"].as_array() {
        if set(&body["connectionIds"]) != set(&old["connectionIds"]) {
            db.execute("DELETE FROM quota_schedules WHERE pool_id=?", [id])?;
        }
        db.execute("DELETE FROM quota_pool_connections WHERE pool_id=?", [id])?;
        for c in members {
            db.execute(
                "INSERT OR IGNORE INTO quota_pool_connections(pool_id,connection_id) VALUES(?,?)",
                params![id, c.as_str()],
            )?;
        }
    }
    if let Some(allocations) = body["allocations"].as_array() {
        // Upsert surviving allocations to retain each key's lending consent.
        db.execute("DELETE FROM quota_allocations WHERE pool_id=? AND api_key_id NOT IN (SELECT json_extract(value,'$.apiKeyId') FROM json_each(?))",params![id,body["allocations"].to_string()])?;
        for a in allocations {
            db.execute("INSERT INTO quota_allocations(pool_id,api_key_id,weight,cap_value,cap_unit,policy) VALUES(?,?,?,?,?,?)
                ON CONFLICT(pool_id,api_key_id) DO UPDATE SET weight=excluded.weight,cap_value=excluded.cap_value,cap_unit=excluded.cap_unit,policy=excluded.policy",
                params![id,a["apiKeyId"].as_str(),a["weight"].as_f64(),a["capValue"].as_f64(),a["capUnit"].as_str(),a["policy"].as_str()])?;
        }
    }
    exclusive(db, id, old, body)?;
    combos::sync(db, id)
}
pub(super) fn handle(db: &Connection, r: &RequestData) -> Result<Response> {
    let mut body = r.body.clone();
    let post = r.method == Method::POST;
    let ensure = post && r.query.get("ensure").is_some_and(|s| s == "true");
    if post && body["connectionIds"].is_null() {
        body["connectionIds"] = json!([body["connectionId"]])
    }
    let mut id = r.id.clone();
    if ensure {
        id=db.query_row("SELECT id FROM quota_pools WHERE name=? AND coalesce(nullif(group_id,''),'group-demo')=coalesce(nullif(?,''),'group-demo') ORDER BY created_at LIMIT 1",
            params![body["name"].as_str(),body["groupId"].as_str()],|row|row.get(0)).optional()?.unwrap_or_default();
    }
    let created = id.is_empty();
    let old = if created {
        if !post {
            return list(db, &r.query);
        }
        id = Uuid::new_v4().to_string();
        Value::Null
    } else {
        let Some(pool) = find(db, &id)? else {
            return Ok(reject(404, "Pool not found"));
        };
        if r.method == Method::GET {
            return Ok(ok(json!({"pool":pool})));
        }
        if r.method == Method::DELETE {
            return remove(db, r);
        }
        pool
    };
    let updated = !created && (!ensure || changed(&old, &body));
    if created || updated {
        if let Some(a) = body["allocations"].as_array()
            && a.len() != fingerprint(&body["allocations"]).len()
        {
            return Ok(reject(
                500,
                "UNIQUE constraint failed: quota_allocations.pool_id, quota_allocations.api_key_id",
            ));
        }
        if body["connectionIds"]
            .as_array()
            .is_some_and(|a| a.len() > 1)
        {
            let providers = strings(
                db,
                "SELECT DISTINCT provider FROM provider_connections WHERE id IN (SELECT value FROM json_each(?)) AND provider<>''",
                [body["connectionIds"].to_string()],
            )?;
            if providers.len() > 1 {
                return Ok(reject(
                    500,
                    &format!(
                        "A quota pool must use a single provider (got: {})",
                        providers.join(", ")
                    ),
                ));
            }
        }
        write(db, &id, &old, &body)?;
    }
    let mut pool = find(db, &id)?.unwrap();
    if post {
        pool.as_object_mut().unwrap().remove("memberBreakdown");
        r.audit(db,if updated{"quota.pool.updated"}else{"quota.pool.created"},&id,json!({"connectionId":pool["connectionId"],"name":pool["name"],"ensure":ensure,"created":created,"updated":updated,"borrowMode":pool["borrowMode"]}))?;
    } else {
        if body.get("borrowMode").is_some() && body["borrowMode"] != old["borrowMode"] {
            body["previousBorrowMode"] = old["borrowMode"].clone()
        }
        r.audit(db, "quota.pool.updated", &id, body)?;
    }
    let response = if ensure {
        json!({"pool":pool,"created":created,"updated":updated})
    } else {
        json!({"pool":pool})
    };
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(response),
    )
        .into_response())
}
pub(super) fn log(db: &Connection, r: &RequestData) -> Result<Response> {
    let limit = r
        .query
        .get("limit")
        .and_then(|s| {
            s.trim_start()
                .trim_start_matches('+')
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse::<u64>()
                .ok()
        })
        .filter(|n| *n > 0)
        .unwrap_or(50)
        .min(200);
    let mut events = rows(
        db,
        "SELECT api_key_id,dimension_key,bucket_index,consumed,updated_at FROM quota_consumption
      WHERE instr(dimension_key,?||':')=1 ORDER BY updated_at DESC LIMIT ?",
        params![r.id, limit],
    )?;
    for e in &mut events {
        let dim = e["dimensionKey"].as_str().unwrap().to_owned();
        let mut parts = dim.splitn(3, ':').skip(1);
        e["unit"] = json!(parts.next().unwrap_or_default());
        e["window"] = json!(parts.next().unwrap_or_default());
    }
    Ok(ok(json!({"events":events})))
}
