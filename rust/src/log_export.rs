// Destination management and backlog projections. Credentials never enter the view.
use super::*;
use axum::{
    extract::Path,
    http::{HeaderMap, Method, Uri},
};
use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, sync::LazyLock};
use uuid::Uuid;
mod bigquery;
mod otlp;
mod runner;
mod schedule;
mod source;
mod validate;
pub(crate) use schedule::{due, expression, run_all};

static SPEC: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("../schema/log-export.json")).unwrap());
const MASK: &str = "__stored__";
pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/log-export/destinations/{id}/test",
            post(runner::execute),
        )
        .route(
            "/api/log-export/destinations/{id}/run",
            post(runner::execute),
        )
        .route("/api/log-export/types", get(handle))
        .route("/api/log-export/status", get(handle))
        .route("/api/log-export/destinations", get(handle).post(handle))
        .route(
            "/api/log-export/destinations/{id}",
            get(handle).put(handle).delete(handle),
        )
}
fn field_names(kind: &str) -> impl Iterator<Item = &'static str> {
    SPEC["configs"][kind]["secrets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}
fn fail(status: StatusCode, msg: impl ToString) -> Response {
    (status, Json(json!({"error":msg.to_string()}))).into_response()
}
fn missing() -> Response {
    fail(StatusCode::NOT_FOUND, "Log export destination not found")
}
fn max_id(db: &Connection) -> Result<i64> {
    Ok(
        db.query_row("SELECT COALESCE(MAX(rowid),0) FROM call_logs", [], |r| {
            r.get(0)
        })?,
    )
}
fn read(db: &Connection, id: Option<&str>) -> Result<Vec<Value>> {
    let mut all = native::rows(
        db,
        "SELECT d.*,(SELECT count(*) FROM call_logs WHERE rowid>d.cursor_row_id) AS pending FROM log_export_destinations d WHERE ?1 IS NULL OR id=?1 ORDER BY created_at",
        [id],
    )?;
    for v in &mut all {
        v["includeBodies"] = json!(v["includeBodies"] == 1);
        v["config"] = v["config"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        for key in ["lastRunAt", "lastStatus", "lastError"] {
            if v.get(key).is_none() {
                v[key] = Value::Null
            }
        }
    }
    Ok(all)
}
// Check imported ciphertext before the restore transaction can replace existing settings.
// Legacy databases may have saved a plain credential. Encrypt it on import.
pub(crate) fn check_import(db: &Connection, secrets: &Secrets) -> Result<()> {
    for row in native::rows(db, "SELECT id,type,config FROM log_export_destinations", [])? {
        let kind = row["type"].as_str().unwrap_or_default();
        let mut config: Value = serde_json::from_str(row["config"].as_str().unwrap_or_default())?;
        ensure!(config.is_object(), "Invalid log export configuration");
        let mut changed = false;
        for name in field_names(kind) {
            if let Some(value) = config[name].as_str().filter(|v| !v.is_empty()) {
                ensure!(
                    secrets.enabled(),
                    "Log export credentials require storage encryption"
                );
                if value.starts_with("enc:v1:") {
                    secrets.decode(value.to_owned())?;
                } else {
                    config[name] = json!(secrets.encode(value)?);
                    changed = true;
                }
            }
        }
        if changed {
            db.execute(
                "UPDATE log_export_destinations SET config=? WHERE id=?",
                params![config.to_string(), row["id"].as_str()],
            )?;
        }
    }
    Ok(())
}
fn view(mut v: Value) -> Value {
    let kind = v["type"].as_str().unwrap_or_default().to_owned();
    let desc = SPEC["types"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == kind);
    v["typeAvailable"] = json!(desc.is_some());
    v["typeLabel"] = desc.map_or_else(|| json!(kind), |d| d["label"].clone());
    // An unregistered type has no secret declaration. Never expose its raw config.
    if desc.is_none() {
        v["config"] = json!({})
    }
    for name in field_names(&kind) {
        if v["config"][name].as_str().is_some_and(|s| !s.is_empty()) {
            v["config"][name] = json!(MASK)
        } else {
            v["config"].as_object_mut().unwrap().remove(name);
        }
    }
    v
}
async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(params): Path<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    if uri.path() == "/api/log-export/types" {
        return Json(json!({"types":SPEC["types"]})).into_response();
    }
    let Some(secrets) = app.shared.clone() else {
        return unsupported();
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let id = params.get("id").map(String::as_str);
            if let Some(id) = id
                && method == Method::DELETE
            {
                if tx.execute("DELETE FROM log_export_destinations WHERE id=?", [id])? == 0 {
                    return Ok(missing());
                }
                tx.commit()?;
                return Ok(Json(json!({"deleted":true})).into_response());
            }
            let mut all = if method == Method::POST {
                vec![]
            } else {
                read(&tx, id)?
            };
            if id.is_some() && all.is_empty() {
                return Ok(missing());
            }
            if method == Method::GET {
                let result = if id.is_some() {
                    json!({"destination":view(all.pop().unwrap())})
                } else {
                    let mut value =
                        json!({"destinations":all.into_iter().map(view).collect::<Vec<_>>()});
                    if uri.path() == "/api/log-export/status" {
                        schedule::status(&tx, &mut value)?;
                        value["maxCallLogRowId"] = json!(max_id(&tx)?);
                    }
                    value
                };
                return Ok(Json(result).into_response());
            }
            let Ok(input) = serde_json::from_slice::<Value>(&bytes) else {
                return Ok(fail(StatusCode::BAD_REQUEST, "Invalid JSON body"));
            };
            let existing = if id.is_some() { all.pop() } else { None };
            let result = save(&tx, existing, input, &secrets)?;
            if result.status().is_success() {
                tx.commit()?
            }
            Ok(result)
        })
        .await
        .unwrap_or_else(internal)
}
fn save(db: &Connection, old: Option<Value>, input: Value, secrets: &Secrets) -> Result<Response> {
    let create = old.is_none();
    let (mut data, mut errors) = validate::fields(
        if create {
            &SPEC["create"]
        } else {
            &SPEC["update"]
        },
        &input,
    );
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut v = old.unwrap_or_else(
        || json!({"id":Uuid::new_v4().to_string(),"createdAt":now,"cursorRowId":0}),
    );
    let kind = if create {
        data["type"].as_str()
    } else {
        v["type"].as_str()
    }
    .unwrap_or_default()
    .to_owned();
    let config_spec = &SPEC["configs"][&kind];
    if !errors.is_empty() {
        if create && !config_spec.is_null() && data["config"].is_object() {
            errors.extend(validate::fields(&config_spec["fields"], &data["config"]).1);
        }
        return Ok(validation::invalid(errors));
    }
    if let Some(cfg) = data.get_mut("config") {
        if config_spec.is_null() {
            return Ok(fail(
                StatusCode::BAD_REQUEST,
                format!("Unknown log export destination type \"{kind}\""),
            ));
        }
        if !create {
            for key in field_names(&kind) {
                if cfg[key] == MASK || cfg.get(key).is_none() {
                    if let Some(encoded) = v["config"][key].as_str() {
                        cfg[key] = json!(secrets.decode(encoded.to_owned())?);
                    } else {
                        cfg.as_object_mut().unwrap().remove(key);
                    }
                }
            }
        }
        let (mut config, details) = validate::fields(&config_spec["fields"], cfg);
        if !details.is_empty() {
            return Ok((StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"Invalid destination configuration","details":details}}))).into_response());
        }
        if create && kind == "otlp-http" && config.get("identitySalt").is_none() {
            config["identitySalt"] = json!(hex::encode(rand::random::<[u8; 32]>()))
        }
        for key in field_names(&kind) {
            if let Some(text) = config[key].as_str().filter(|s| !s.is_empty()) {
                if !secrets.enabled() {
                    return Ok(fail(
                        StatusCode::BAD_REQUEST,
                        "This destination stores a credential, which requires STORAGE_ENCRYPTION_KEY to be configured. Without it the credential would be written to SQLite in plaintext.",
                    ));
                }
                config[key] = json!(secrets.encode(text)?);
            }
        }
        *cfg = config;
    }
    if create && data["startFromCurrentPosition"] == true {
        v["cursorRowId"] = json!(max_id(db)?)
    }
    v.as_object_mut()
        .unwrap()
        .extend(data.as_object().unwrap().clone());
    let text = |name: &str| v[name].as_str().unwrap();
    db.execute("INSERT INTO log_export_destinations(id,name,type,enabled,config,batch_size,include_bodies,max_body_bytes,max_rows_per_run,cursor_row_id,created_at,updated_at)
 VALUES(?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,enabled=excluded.enabled,config=excluded.config,batch_size=excluded.batch_size,include_bodies=excluded.include_bodies,max_body_bytes=excluded.max_body_bytes,max_rows_per_run=excluded.max_rows_per_run,updated_at=excluded.updated_at",
 params![text("id"),text("name"),text("type"),v["enabled"].as_bool(),v["config"].to_string(),v["batchSize"].as_i64(),v["includeBodies"].as_bool(),v["maxBodyBytes"].as_i64(),v["maxRowsPerRun"].as_i64(),v["cursorRowId"].as_i64(),text("createdAt"),now])?;
    let item = read(db, Some(text("id")))?.pop().unwrap();
    Ok((
        if create {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(json!({"destination":view(item)})),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_export_credentials_are_encrypted_and_corrupt_backups_are_rejected() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../schema/native018_log_export.sql"))
            .unwrap();
        db.execute("INSERT INTO log_export_destinations(id,name,type,config,created_at,updated_at) VALUES('local','logs','bigquery',?,datetime('now'),datetime('now'))",[json!({"serviceAccountJson":"fixture"}).to_string()]).unwrap();
        let off = Secrets::new(None).unwrap();
        assert!(check_import(&db, &off).is_err());
        let on = Secrets::new(Some("fixture".into())).unwrap();
        check_import(&db, &on).unwrap();
        let stored: String = db
            .query_row(
                "SELECT json_extract(config,'$.serviceAccountJson') FROM log_export_destinations",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(stored.starts_with("enc:v1:"));
        assert_eq!(on.decode(stored).unwrap(), "fixture");
        db.execute(
            "UPDATE log_export_destinations SET config=?",
            [json!({"serviceAccountJson":"enc:v1:broken"}).to_string()],
        )
        .unwrap();
        assert!(check_import(&db, &on).is_err());
    }
}
