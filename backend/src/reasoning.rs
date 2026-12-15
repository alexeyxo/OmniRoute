// Reasoning rules are shared between the editor, simulation and live requests.
use super::*;
use axum::{
    extract::Path,
    http::{HeaderMap, Method, Uri},
};
use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use uuid::Uuid;

mod combo;
mod intent;
mod policy;
mod validate;
pub(crate) use policy::{apply, route};
pub(crate) use validate::conditions as rule_conditions;
static SPEC: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("../schema/reasoning.json")).unwrap());

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/settings/reasoning-routing-rules",
            get(handle).post(handle),
        )
        .route(
            "/api/settings/reasoning-routing-rules/{id}",
            get(handle).patch(handle).delete(handle),
        )
        .route(
            "/api/settings/reasoning-routing-rules/simulate",
            post(handle),
        )
}
fn tags(v: &Value) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let items = match v.as_str() {
        Some(t) => t.split(',').collect::<Vec<_>>(),
        None => v
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect(),
    };
    items
        .into_iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect()
}
fn reject(code: u16, msg: &str) -> Response {
    let label = if code == 404 {
        "model_not_found"
    } else {
        "bad_request"
    };
    (
        StatusCode::from_u16(code).unwrap(),
        Json(json!({"error":{"message":msg,"type":"invalid_request_error","code":label}})),
    )
        .into_response()
}
fn ok(v: Value) -> Response {
    Json(v).into_response()
}
fn read(db: &Connection, id: Option<&str>, enabled: bool) -> Result<Vec<Value>> {
    let mut list = native::rows(
        db,
        "SELECT * FROM reasoning_routing_rules WHERE (?1 IS NULL OR id=?1) AND (?2=0 OR enabled=1)
        ORDER BY priority DESC,created_at,id",
        params![id, enabled],
    )?;
    for rule in &mut list {
        for field in [
            "apiKeyId",
            "comboId",
            "connectionId",
            "modelPattern",
            "targetEffort",
            "targetModel",
            "targetComboId",
            "budgetTokens",
        ] {
            if rule.get(field).is_none() {
                rule[field] = Value::Null
            }
        }
        let raw = rule["requestTags"]
            .as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        rule["requestTags"] = json!(tags(&raw));
    }
    Ok(list)
}
pub(crate) fn enabled(db: &Connection) -> Result<Vec<Value>> {
    read(db, None, true)
}
fn save(db: &Connection, mut rule: Value, created: bool) -> Result<Response> {
    let mut errors = vec![];
    for (name, table, label) in [
        ("apiKeyId", "api_keys", "API key"),
        ("comboId", "combos", "source combo"),
        (
            "connectionId",
            "provider_connections",
            "provider connection",
        ),
        ("targetComboId", "combos", "target combo"),
    ] {
        if let Some(id) = rule[name].as_str()
            && !db.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=?)"),
                [id],
                |r| r.get::<_, bool>(0),
            )?
        {
            errors.push(format!("The referenced {label} does not exist"))
        }
    }
    if !errors.is_empty() {
        return Ok(reject(400, &errors.join("; ")));
    }
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if created {
        rule["id"] = json!(Uuid::new_v4().to_string());
        rule["createdAt"] = json!(now);
    }
    rule["updatedAt"] = json!(now);
    let text = |k: &str| rule[k].as_str();
    db.execute("INSERT INTO reasoning_routing_rules(id,name,description,scope,api_key_id,combo_id,connection_id,model_pattern,
      source_effort,request_tags,tag_match_mode,effort_mode,target_effort,target_kind,target_model,target_combo_id,
      budget_action,budget_tokens,priority,enabled,created_at,updated_at)
      VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
      ON CONFLICT(id) DO UPDATE SET name=excluded.name,description=excluded.description,scope=excluded.scope,
        api_key_id=excluded.api_key_id,combo_id=excluded.combo_id,connection_id=excluded.connection_id,model_pattern=excluded.model_pattern,
        source_effort=excluded.source_effort,request_tags=excluded.request_tags,tag_match_mode=excluded.tag_match_mode,
        effort_mode=excluded.effort_mode,target_effort=excluded.target_effort,target_kind=excluded.target_kind,
        target_model=excluded.target_model,target_combo_id=excluded.target_combo_id,budget_action=excluded.budget_action,
        budget_tokens=excluded.budget_tokens,priority=excluded.priority,enabled=excluded.enabled,updated_at=excluded.updated_at",
        params![text("id"),text("name"),text("description"),text("scope"),text("apiKeyId"),text("comboId"),text("connectionId"),text("modelPattern"),
            text("sourceEffort"),rule["requestTags"].to_string(),text("tagMatchMode"),text("effortMode"),text("targetEffort"),text("targetKind"),text("targetModel"),text("targetComboId"),
            text("budgetAction"),rule["budgetTokens"].as_i64(),rule["priority"].as_i64(),rule["enabled"].as_bool(),text("createdAt"),now])?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(json!({"rule":rule}))).into_response())
}
async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    method: Method,
    Path(params): Path<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let id = params.get("id").map(String::as_str);
            let simulate = uri.path().ends_with("/simulate");
            let missing = || reject(404, "Rule not found");
            let old = if let Some(id) = id {
                let Some(rule) = read(&tx, Some(id), false)?.pop() else {
                    return Ok(missing());
                };
                if method == Method::GET {
                    return Ok(ok(json!({"rule":rule})));
                }
                if method == Method::DELETE {
                    tx.execute("DELETE FROM reasoning_routing_rules WHERE id=?", [id])?;
                    tx.commit()?;
                    return Ok(ok(json!({"success":true})));
                }
                Some(rule)
            } else {
                if method == Method::GET {
                    return Ok(ok(json!({"rules":read(&tx,None,false)?})));
                }
                None
            };
            let parsed = match validate::parse(&bytes, old.as_ref(), simulate) {
                Ok(v) => v,
                Err(e) if e.is_empty() => {
                    return Ok(reject(400, "Reasoning routing rule validation failed"));
                }
                Err(e) => return Ok(validation::invalid(e)),
            };
            if simulate {
                return policy::simulate(&tx, &parsed);
            }
            let response = save(&tx, parsed, old.is_none())?;
            tx.commit()?;
            Ok(response)
        })
        .await
        .unwrap_or_else(internal)
}
