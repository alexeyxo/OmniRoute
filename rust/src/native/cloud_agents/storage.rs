use super::*;
use rusqlite::Row;

fn mask(key: &str) -> String {
    let chars: Vec<_> = key.encode_utf16().collect();
    if chars.len() <= 4 {
        "****".into()
    } else {
        format!(
            "****{}",
            String::from_utf16_lossy(&chars[chars.len() - 4..])
        )
    }
}

pub(super) async fn credentials(State(app): State<App>) -> Response {
    let secrets = app.shared.clone().unwrap();
    respond(app.store.run(move|db|{
        let data=db.prepare("SELECT provider_id,api_key_encrypted,base_url,updated_at FROM cloud_agent_credentials")?
            .query_map([],|r|{
                let key=secrets.decode(r.get(1)?).unwrap_or_default();
                Ok(json!({"providerId":r.get::<_,String>(0)?,"apiKey":mask(&key),
                    "baseUrl":r.get::<_,Option<String>>(2)?,"updatedAt":r.get::<_,String>(3)?}))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"data":data}))
    }).await)
}

pub(super) async fn save(State(app): State<App>, bytes: axum::body::Bytes) -> Response {
    let mut v = match validate::parse(&bytes, validate::Schema::Credential) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let secrets = app.shared.as_ref().unwrap();
    let raw = v["apiKey"].as_str().unwrap();
    let Ok(cipher) = secrets.encode(raw) else {
        return problem(500, "Failed to encrypt API key");
    };
    if !secrets.enabled() {
        return problem(500, "Failed to encrypt API key");
    }
    v["apiKey"] = json!(mask(raw));
    match app.store.run(move|db|{
        db.execute("INSERT INTO cloud_agent_credentials(provider_id,api_key_encrypted,base_url,updated_at)
            VALUES(?,?,?,datetime('now')) ON CONFLICT(provider_id) DO UPDATE SET
            api_key_encrypted=excluded.api_key_encrypted,base_url=excluded.base_url,updated_at=excluded.updated_at",
            params![v["providerId"].as_str(),cipher,v["baseUrl"].as_str()])?;
        Ok(json!({"data":{"providerId":v["providerId"],"apiKey":v["apiKey"],"baseUrl":v["baseUrl"]}}))
    }).await{
        Ok(data)=>(StatusCode::CREATED,Json(data)).into_response(),
        Err(e)=>internal(e)
    }
}

pub(super) fn credential(
    db: &Connection,
    secrets: &Secrets,
    provider: Provider,
    task: bool,
) -> Result<Option<Credential>> {
    // Do not pair a provider connection's key with another credential's custom URL.
    if task {
        let mut stmt = db.prepare(
            "SELECT api_key,access_token FROM provider_connections
            WHERE provider=? AND is_active=1 ORDER BY priority ASC, updated_at DESC",
        )?;
        let mut rows = stmt.query([provider.id()])?;
        while let Some(r) = rows.next()? {
            for i in 0..2 {
                if let Some(value) = r.get::<_, Option<String>>(i)?
                    && let Ok(key) = secrets.decode(value)
                    && !key.trim().is_empty()
                {
                    return Ok(Some(Credential {
                        key: key.trim().into(),
                        url: None,
                    }));
                }
            }
        }
    }
    let stored = db
        .query_row(
            "SELECT api_key_encrypted,base_url FROM cloud_agent_credentials WHERE provider_id=?",
            [provider.id()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    Ok(stored.and_then(|(cipher, url)| {
        let key = secrets.decode(cipher).ok()?;
        (!key.is_empty()).then_some(Credential { key, url })
    }))
}

fn task(r: &Row<'_>) -> rusqlite::Result<Value> {
    let text = |k: &str| r.get::<_, Option<String>>(k);
    let read = |k: &str, fallback: Value| -> rusqlite::Result<Value> {
        let Some(s) = text(k)?.filter(|s| !s.is_empty()) else {
            return Ok(if k == "result" { Value::Null } else { fallback });
        };
        Ok(serde_json::from_str(&s).unwrap_or(fallback))
    };
    Ok(
        json!({"id":text("id")?,"providerId":text("provider_id")?,"externalId":text("external_id")?,
        "status":text("status")?,"prompt":text("prompt")?,"source":read("source",json!({}))?,
        "options":read("options",json!({}))?,"result":read("result",json!({}))?,
        "activities":read("activities",json!([]))?,"error":text("error")?,
        "createdAt":text("created_at")?,"updatedAt":text("updated_at")?,"completedAt":text("completed_at")?}),
    )
}

pub(super) fn find(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row("SELECT * FROM cloud_agent_tasks WHERE id=?", [id], task)
        .optional()?)
}

pub(super) async fn list(
    State(app): State<App>,
    Query(query): Query<Vec<(String, String)>>,
) -> Response {
    let first = |name: &str| {
        query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    let provider = first("provider");
    let status = first("status").filter(|_| provider.is_none());
    let raw = first("limit").unwrap_or_default();
    let raw = raw.trim_start();
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    let limit = raw[..raw.len() - digits.len() + n]
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .unwrap_or(50.)
        .clamp(1., 500.) as i64;
    respond(
        app.store
            .run(move |db| {
                let data = db
                    .prepare(
                        "SELECT * FROM cloud_agent_tasks WHERE (?1 IS NULL OR provider_id=?1)
            AND (?2 IS NULL OR status=?2) ORDER BY created_at DESC LIMIT ?3",
                    )?
                    .query_map(params![provider, status, limit], task)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(json!({"data":data}))
            })
            .await,
    )
}

async fn remove(app: App, id: String, required: bool) -> Response {
    match app
        .store
        .run(move |db| Ok(db.execute("DELETE FROM cloud_agent_tasks WHERE id=?", [id])?))
        .await
    {
        Ok(0) if required => missing(),
        Ok(_) => Json(json!({"success":true})).into_response(),
        Err(e) => internal(e),
    }
}
pub(super) async fn delete(State(app): State<App>, Path(id): Path<String>) -> Response {
    remove(app, id, true).await
}
pub(super) async fn delete_query(
    State(app): State<App>,
    Query(query): Query<Vec<(String, String)>>,
) -> Response {
    match query.into_iter().find(|(k, _)| k == "id") {
        Some((_, id)) if !id.is_empty() => remove(app, id, false).await,
        _ => problem(400, "Task ID required"),
    }
}

pub(super) fn insert(db: &Connection, v: &Value) -> Result<()> {
    db.execute("INSERT INTO cloud_agent_tasks(id,provider_id,external_id,status,prompt,source,options,created_at,updated_at)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8)",params![v["id"].as_str(),v["providerId"].as_str(),nonempty(&v["externalId"]),
        v["status"].as_str(),v["prompt"].as_str(),v["source"].to_string(),v["options"].to_string(),v["createdAt"].as_str()])?;
    Ok(())
}

pub(super) enum Change {
    Sync(Value),
    Message(Value),
    Status(&'static str),
}
pub(super) fn update(db: &Connection, id: &str, change: Change) -> Result<Option<Value>> {
    let tx = db.unchecked_transaction()?;
    match change {
        Change::Sync(v) => {
            let done = matches!(v["status"].as_str(), Some("completed" | "failed")).then(now);
            let result = v
                .get("result")
                .filter(|v| !v.is_null())
                .map(Value::to_string);
            tx.execute("UPDATE cloud_agent_tasks SET status=?,result=?,activities=?,error=?,completed_at=?,
                updated_at=datetime('now') WHERE id=? AND status<>'cancelled'",
                params![v["status"].as_str(),result,v["activities"].to_string(),nonempty(&v["error"]),done,id])?;
        }
        Change::Status(status) => {
            tx.execute("UPDATE cloud_agent_tasks SET status=?,updated_at=datetime('now') WHERE id=? AND status<>'cancelled'",[status,id])?;
        }
        Change::Message(activity) => {
            tx.execute("UPDATE cloud_agent_tasks SET activities=json_insert(CASE WHEN json_valid(activities)
                THEN activities ELSE '[]' END,'$[#]',json(?)),updated_at=datetime('now') WHERE id=? AND status<>'cancelled'",
                params![activity.to_string(),id])?;
        }
    }
    let row = find(&tx, id)?;
    tx.commit()?;
    Ok(row)
}
