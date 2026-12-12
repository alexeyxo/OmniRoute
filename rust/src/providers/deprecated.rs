// Only providers retired in open-sse/services/tokenRefresh.ts are eligible.
use super::*;
use axum::http::HeaderMap;
use rusqlite::Connection;
use std::collections::HashSet;

const LEGACY: &str = "gemini-cli";
const NOTICE: &str = concat!(
    "The gemini-cli provider was discontinued and is not routable. Re-add this account ",
    "under the `gemini` provider — it uses the same Google OAuth client, so the same ",
    "login works and the account becomes usable again."
);

fn list(db: &Connection) -> Result<Value> {
    let mut query=db.prepare("SELECT id,coalesce(name,'') FROM provider_connections WHERE provider=? ORDER BY priority,updated_at DESC")?;
    let entries = query
        .query_map([LEGACY], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (ids, names): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
    if ids.is_empty() {
        return Ok(json!({"leftovers":[]}));
    }
    Ok(
        json!({"leftovers":[{"provider":LEGACY,"reason":NOTICE,"migrateTo":"gemini","connectionIds":ids,"names":names}]}),
    )
}

fn prune_combos(db: &Connection, ids: &HashSet<String>) -> Result<()> {
    let rows = db
        .prepare("SELECT id,data FROM combos")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, raw) in rows {
        let mut combo: Value = serde_json::from_str(&raw)?;
        let mut changed = false;
        let Some(steps) = combo.get_mut("models").and_then(Value::as_array_mut) else {
            continue;
        };
        for step in steps {
            let Some(allowed) = step
                .get_mut("allowedConnectionIds")
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            // An empty allowlist means unrestricted. Keep a fully stale list
            // pinned rather than broadening the allowed connections.
            let alive = |v: &Value| v.as_str().is_some_and(|k| !ids.contains(k));
            if allowed.iter().any(alive) {
                let old = allowed.len();
                allowed.retain(alive);
                changed |= allowed.len() != old;
            }
        }
        if changed {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            combo["updatedAt"] = json!(now);
            db.execute(
                "UPDATE combos SET data=?,updated_at=? WHERE id=?",
                params![combo.to_string(), now, id],
            )?;
        }
    }
    Ok(())
}
fn purge(db: &Connection, dir: &std::path::Path) -> Result<Value> {
    let ids = db
        .prepare("SELECT id FROM provider_connections WHERE provider=?")?
        .query_map([LEGACY], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    if !ids.is_empty() {
        database::pre_write(db, dir)?;
    }
    let tx = db.unchecked_transaction()?;
    for id in &ids {
        tx.execute("DELETE FROM quota_snapshots WHERE connection_id=?", [id])?;
        tx.execute(
            "DELETE FROM proxy_assignments WHERE scope='account' AND scope_id=?",
            [id],
        )?;
        tx.execute("DELETE FROM key_value WHERE namespace='lkgp' AND json_extract(CASE WHEN json_valid(value) THEN value END,'$.connectionId')=?",[id])?;
    }
    if !ids.is_empty() {
        prune_combos(&tx, &ids)?;
    }
    if let Some(Value::Array(mut models)) = dashboard::values(&tx, "customModels")?.remove(LEGACY) {
        models.retain(|v| v["source"] != "sync" || v["isHidden"] == true);
        native::put(&tx, "customModels", LEGACY, &Value::Array(models))?;
    }
    let deleted = tx.execute(
        "DELETE FROM provider_connections WHERE provider=?",
        [LEGACY],
    )?;
    tx.commit()?;
    Ok(json!({"deleted":deleted}))
}
pub(super) async fn handle(
    State(app): State<App>,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    if method == Method::POST {
        let Ok(input) = serde_json::from_slice::<Value>(&body) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Invalid JSON body"})),
            )
                .into_response();
        };
        if !input.is_object() {
            let kind = match input {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                _ => "number",
            };
            return validation::invalid(vec![
                json!({"field":"","message":format!("Invalid input: expected object, received {kind}")}),
            ]);
        }
        if input["provider"].as_str().is_none_or(str::is_empty) {
            return validation::invalid(validation::string_issues(&input, &["provider"]));
        }
        if input["provider"] != LEGACY {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Provider is not deprecated"})),
            )
                .into_response();
        }
    }
    let dir = app.server.as_ref().unwrap().data.clone();
    app.store
        .run(move |db| {
            let result = if method == Method::GET {
                list(db)?
            } else {
                purge(db, &dir)?
            };
            Ok(Json(result).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
