use super::*;
use input::Kind;

// Project only public fields. Keep JSON text fields as strings for the dashboard.
fn records(db: &Connection, id: Option<&str>) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id,name,token_prefix AS tokenPrefix,description,combo_id AS comboId,
        allowed_models AS allowedModels,max_tokens_per_request AS maxTokensPerRequest,
        max_requests_per_minute AS maxRequestsPerMinute,max_requests_per_day AS maxRequestsPerDay,
        max_cost_per_day AS maxCostPerDay,enabled,created_at AS createdAt,updated_at AS updatedAt,
        expires_at AS expiresAt,last_used_at AS lastUsedAt,metadata AS meta
        FROM relay_tokens WHERE ?1 IS NULL OR id=?1 ORDER BY created_at DESC",
    )?;
    let mut rows = stmt
        .query_map([id], |r| admin::row_value(r, true))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for row in &mut rows {
        let meta = row.as_object_mut().unwrap().remove("meta");
        if id.is_some() {
            row["metadata"] = meta.unwrap_or_default();
        }
    }
    Ok(rows)
}
pub(in crate::auth) async fn list(State(app): State<App>) -> Response {
    app.store
        .run(|db| Ok(reply(Value::Array(records(db, None)?))))
        .await
        .unwrap_or_else(failure)
}
pub(in crate::auth) async fn mint(State(app): State<App>, body: Bytes) -> Response {
    let v = match input::parse(&body, Kind::Relay) {
        Ok(v) => v,
        Err(e) => return *e,
    };
    app.store
        .run(move |db| issue(db, v))
        .await
        .unwrap_or_else(failure)
}

fn issue(db: &Connection, v: Value) -> Result<Response> {
    let id = format!("rl_{}", hex::encode(rand::random::<[u8; 16]>()));
    let secret = format!("relay_{}", hex::encode(rand::random::<[u8; 24]>()));
    let prefix = format!("rl_{}", &secret[6..14]);
    let models = v
        .get("allowedModels")
        .cloned()
        .unwrap_or_else(|| json!(["*"]));
    let metadata = v.get("metadata").cloned().unwrap_or_else(|| json!({}));
    let now = routing::timestamp();
    db.execute(
        "INSERT INTO relay_tokens(
        id,name,token_hash,token_prefix,description,combo_id,allowed_models,
        max_tokens_per_request,max_requests_per_minute,max_requests_per_day,max_cost_per_day,
        enabled,created_at,updated_at,expires_at,metadata) VALUES(?,?,?,?,?,?,?,?,?,?,?,1,?,?,?,?)",
        params![
            id,
            v["name"].as_str(),
            digest(&secret),
            prefix,
            v["description"].as_str().unwrap_or_default(),
            v["comboId"].as_str(),
            models.to_string(),
            v["maxTokensPerRequest"].as_i64().unwrap_or(128000),
            v["maxRequestsPerMinute"].as_i64().unwrap_or(60),
            v["maxRequestsPerDay"].as_i64().unwrap_or(10000),
            v["maxCostPerDay"].as_f64().unwrap_or_default(),
            now,
            now,
            v["expiresAt"].as_i64(),
            metadata.to_string(),
        ],
    )?;
    Ok(reply(
        json!({"id":id,"name":v["name"],"rawToken":secret,"tokenPrefix":prefix}),
    ))
}
fn update(db: &Connection, id: &str, v: Value) -> Result<()> {
    db.execute(
        "UPDATE relay_tokens SET updated_at=?,enabled=coalesce(?,enabled),name=coalesce(?,name),
        description=coalesce(?,description),combo_id=coalesce(?,combo_id),allowed_models=coalesce(?,allowed_models),
        max_tokens_per_request=coalesce(?,max_tokens_per_request),
        max_requests_per_minute=coalesce(?,max_requests_per_minute),
        max_requests_per_day=coalesce(?,max_requests_per_day),max_cost_per_day=coalesce(?,max_cost_per_day) WHERE id=?",
        params![
            routing::timestamp(),
            v["enabled"].as_bool(),
            v["name"].as_str(),
            v["description"].as_str(),
            v["comboId"].as_str(),
            v.get("allowedModels").map(Value::to_string),
            v["maxTokensPerRequest"].as_i64(),
            v["maxRequestsPerMinute"].as_i64(),
            v["maxRequestsPerDay"].as_i64(),
            v["maxCostPerDay"].as_f64(),
            id,
        ],
    )?;
    Ok(())
}
fn details(db: &Connection, id: &str, row: &mut Value) -> Result<()> {
    let now = routing::timestamp();
    let usage = |since: u64| {
        db.query_row(
            "SELECT count(*), coalesce(sum(cost), 0) FROM relay_logs
             WHERE token_id=? AND created_at>=?",
            params![id, since],
            |r| {
                Ok(json!({
                    "requestCount": r.get::<_, u64>(0)?,
                    "totalCost": r.get::<_, f64>(1)?
                }))
            },
        )
    };
    row["usage"] = json!({"lastHour":usage(now-3600)?,"lastDay":usage(now-86400)?});
    let mut stmt =
        db.prepare("SELECT * FROM relay_logs WHERE token_id=? ORDER BY created_at DESC LIMIT 20")?;
    row["logs"] = Value::Array(
        stmt.query_map([id], |r| admin::row_value(r, true))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    );
    Ok(())
}
pub(in crate::auth) async fn item(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
    body: Bytes,
) -> Response {
    let patch = if method == Method::PATCH {
        match input::parse(&body, Kind::Patch) {
            Ok(v) => Some(v),
            Err(e) => return *e,
        }
    } else {
        None
    };
    app.store
        .run(move |db| {
            if method == Method::DELETE {
                db.execute("DELETE FROM relay_tokens WHERE id=?", [id])?;
                return Ok(reply(json!({"success":true})));
            }
            let tx = db.unchecked_transaction()?;
            if let Some(v) = patch {
                update(&tx, &id, v)?;
            }
            let Some(mut row) = records(&tx, Some(&id))?.pop() else {
                return Ok(error_json(StatusCode::NOT_FOUND, "Token not found"));
            };
            if method != Method::PATCH {
                details(&tx, &id, &mut row)?;
            }
            tx.commit()?;
            Ok(reply(row))
        })
        .await
        .unwrap_or_else(failure)
}
