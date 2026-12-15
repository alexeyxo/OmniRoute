use super::*;

fn slug(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if s.is_empty() { "pool".into() } else { s }
}
fn members(db: &Connection, id: &str) -> Result<Vec<Value>> {
    rows(
        db,
        "SELECT c.id,c.provider,coalesce(g.name,p.name) AS group_name FROM quota_pools p
        LEFT JOIN quota_groups g ON g.id=coalesce(nullif(p.group_id,''),'group-demo')
        LEFT JOIN quota_pool_connections m ON m.pool_id=p.id
        JOIN provider_connections c ON c.id=coalesce(m.connection_id,p.connection_id)
        WHERE p.id=? AND c.provider<>'' ORDER BY m.created_at,m.rowid",
        [id],
    )
}
fn prefix(member: &Value) -> String {
    format!(
        "qtSd/{}/{}/",
        slug(member["groupName"].as_str().unwrap()),
        member["provider"].as_str().unwrap()
    )
}
pub(super) fn remove(db: &Connection, id: &str) -> Result<()> {
    if let Some(first) = members(db, id)?.first() {
        db.execute("DELETE FROM combos WHERE instr(name,?)=1 AND json_extract(data,'$.strategy')='quota-share'",[prefix(first)])?;
    }
    Ok(())
}
fn model_ids(db: &Connection, provider: &str, conn: &str) -> Result<Vec<String>> {
    let mut result = vec![];
    let mut seen = BTreeSet::new();
    let mut add = |id: &str| {
        if !id.is_empty() && seen.insert(id.to_owned()) {
            result.push(id.to_owned())
        }
    };
    for (alias, entry) in catalog::SNAPSHOT["catalog"].as_object().unwrap() {
        if entry["id"] != provider {
            continue;
        }
        for m in entry["models"].as_array().into_iter().flatten() {
            if let Some(id) = m["id"].as_str() {
                add(id.strip_prefix(&format!("{alias}/")).unwrap_or(id))
            }
        }
    }
    for text in strings(
        db,
        "SELECT value FROM key_value WHERE (namespace='customModels' AND key=?)
        OR (namespace='syncedAvailableModels' AND key=?) ORDER BY namespace",
        params![provider, format!("{provider}:{conn}")],
    )? {
        for m in array(&json!(text)).as_array().unwrap() {
            if let Some(id) = m["id"].as_str() {
                add(id.trim())
            }
        }
    }
    Ok(result)
}
pub(super) fn sync(db: &Connection, id: &str) -> Result<()> {
    let members = members(db, id)?;
    let Some(first) = members.first() else {
        return Ok(());
    };
    let prefix = prefix(first);
    let mut desired = BTreeMap::new();
    let mut order = vec![];
    for member in members {
        let provider = member["provider"].as_str().unwrap();
        let conn = member["id"].as_str().unwrap();
        for model in model_ids(db, provider, conn)? {
            let name = format!("{prefix}{model}");
            let steps = desired.entry(name.clone()).or_insert_with(|| {
                order.push(name);
                vec![]
            });
            steps.push(json!({"kind":"model","model":format!("{provider}/{model}"),"providerId":provider,"connectionId":conn,"weight":100}));
        }
    }
    let stamp = now();
    let mut sort: i64 =
        db.query_row("SELECT coalesce(max(sort_order),0) FROM combos", [], |r| {
            r.get(0)
        })?;
    for name in order {
        let steps = &desired[&name];
        let key = Uuid::new_v4().to_string();
        let data = json!({"id":key,"name":name,"isActive":true,"isHidden":true,"strategy":"quota-share","models":steps,"createdAt":stamp,"updatedAt":stamp});
        sort += 1;
        db.execute("INSERT INTO combos(id,name,data,created_at,updated_at,sort_order) VALUES(?,?,?,?,?,?)
            ON CONFLICT(name) DO UPDATE SET data=json_set(excluded.data,'$.id',combos.id,'$.createdAt',combos.created_at),updated_at=excluded.updated_at
            WHERE json_extract(combos.data,'$.strategy')='quota-share'",params![key,name,data.to_string(),stamp,stamp,sort])?;
    }
    for name in strings(
        db,
        "SELECT name FROM combos WHERE instr(name,?)=1 AND json_extract(data,'$.strategy')='quota-share'",
        [prefix],
    )? {
        if !desired.contains_key(&name) {
            db.execute("DELETE FROM combos WHERE name=?", [name])?;
        }
    }
    Ok(())
}
pub(crate) fn scope(db: &Connection, key: &str) -> Result<(Vec<String>, Vec<String>)> {
    let groups=rows(db,"SELECT DISTINCT coalesce(g.name,p.group_id) group_name,c.id FROM quota_pools p
        LEFT JOIN quota_groups g ON p.group_id=g.id
        LEFT JOIN quota_pool_connections m ON m.pool_id=p.id
        JOIN provider_connections c ON c.id=coalesce(m.connection_id,p.connection_id)
        WHERE c.provider<>'' AND p.group_id IN (SELECT a.group_id FROM quota_pools a JOIN api_keys k ON k.id=?
        JOIN json_each(k.allowed_quotas) q ON q.value=a.id)",[key])?;
    let slugs: BTreeSet<_> = groups
        .iter()
        .map(|g| slug(g["groupName"].as_str().unwrap()))
        .collect();
    let conns = groups
        .iter()
        .map(|g| g["id"].as_str().unwrap().to_owned())
        .collect();
    let names=strings(db,"SELECT name FROM combos WHERE instr(name,'qtSd/')=1 ORDER BY sort_order,name COLLATE NOCASE",[])?
        .into_iter().filter(|name|{
            let mut parts=name.splitn(4,'/').skip(1);
            slugs.contains(parts.next().unwrap_or_default())&&parts.next().is_some_and(|s|!s.is_empty())&&parts.next().is_some_and(|s|!s.is_empty())
        }).collect();
    Ok((names, conns))
}
pub(super) fn models(db: &Connection, key: &str) -> Result<Response> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM api_keys WHERE id=?)",
        [key],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(reject(404, "API key not found"));
    }
    Ok(ok(json!({"models":scope(db,key)?.0})))
}
