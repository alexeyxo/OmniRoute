// Dashboard storage controls. All maintenance uses the same serialized SQLite
// connection as inference so that backups and PRAGMA changes see a consistent DB.
use super::*;
use axum::{
    body::Bytes,
    http::{Method, Uri},
};
use chrono::{SecondsFormat, Utc};
use rusqlite::Connection;
use std::{fs, path::Path, sync::LazyLock};

pub(super) mod cleanup;
mod vacuum;
pub(super) async fn tick(app: &App) -> Result<()> {
    if cleanup::disabled() {
        return Ok(());
    }
    vacuum::tick(app).await
}
mod validate;
const NS: &str = "databaseSettings";
static CONFIG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../schema/database.json")).expect("database settings")
});
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/settings/database",
            get(settings).patch(settings).put(settings),
        )
        .route("/api/settings/database/integrity-check", post(diagnostics))
        .route("/api/settings/database/refresh-stats", post(diagnostics))
        .route(
            "/api/settings/database/vacuum",
            get(vacuum::state).post(vacuum::manual),
        )
        .route("/api/db/health", get(diagnostics).post(diagnostics))
}
fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn number(db: &Connection, name: &str) -> Result<i64> {
    Ok(db.pragma_query_value(None, name, |r| r.get(0))?)
}
pub(crate) fn cache_defaults() -> Value {
    CONFIG["defaults"]["cache"].clone()
}
fn read(db: &Connection) -> Result<Value> {
    let mut config = CONFIG["defaults"].clone();
    config["retention"]["callLogs"] = native::call_retention().into();
    for (key, value) in dashboard::values(db, NS)? {
        if let Some((section, field)) = key.split_once('.')
            && CONFIG["schemas"][section].get(field).is_some()
        {
            config[section][field] = value;
        }
    }
    let main = dashboard::values(db, "settings")?;
    for (name, field) in [
        ("call_log_pipeline_enabled", "callLogPipelineEnabled"),
        ("detailed_logs_enabled", "detailedLogsEnabled"),
    ] {
        if let Some(v) = main.get(name).and_then(Value::as_bool) {
            config["logs"][field] = v.into();
        }
    }
    for field in CONFIG["schemas"]["cache"].as_object().unwrap().keys() {
        if let Some(v) = main.get(field) {
            config["cache"][field] = v.clone();
        }
    }
    Ok(config)
}
pub(super) fn usage_days(db: &Connection) -> Result<u64> {
    Ok(dashboard::values(db, NS)?
        .get("retention.usageHistory")
        .and_then(Value::as_u64)
        .filter(|n| (1..=36500).contains(n))
        .unwrap_or_else(|| {
            CONFIG["defaults"]["retention"]["usageHistory"]
                .as_u64()
                .unwrap_or(30)
        }))
}
pub(super) fn retention(db: &Connection) -> Result<u32> {
    Ok(dashboard::values(db, NS)?
        .get("retention.callLogs")
        .and_then(Value::as_u64)
        .filter(|n| (1..=3650).contains(n))
        .map(|n| n as u32)
        .unwrap_or_else(native::call_retention))
}
pub(super) fn configure(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("database/usage_totals.sql"))?;
    let config = read(db)?;
    cache_size(db, &config)?;
    if !dashboard::values(db, NS)?.contains_key("vacuum.state") {
        vacuum::reschedule(db, &config)?;
    }
    if config["optimization"]["optimizeOnStartup"] == true {
        db.execute_batch("PRAGMA optimize;")?;
    }
    Ok(())
}
fn cache_size(db: &Connection, config: &Value) -> Result<()> {
    let kb = config["optimization"]["cacheSize"]
        .as_i64()
        .unwrap_or(16384)
        .clamp(1, 1000000);
    db.pragma_update(None, "cache_size", -kb)?;
    Ok(())
}
fn view(db: &Connection, dir: &Path) -> Result<Value> {
    let mut config = read(db)?;
    let file = dir.join("storage.sqlite");
    let wal = fs::metadata(dir.join("storage.sqlite-wal"))
        .map(|m| m.len())
        .unwrap_or_default();
    let version = db.query_row(
        "SELECT max(CAST(version AS INTEGER)) FROM _omniroute_migrations",
        [],
        |r| r.get::<_, i64>(0),
    )?;
    let pages = number(db, "page_count")?;
    let size = number(db, "page_size")?;
    let saved = dashboard::values(db, NS)?;
    let last = saved
        .get("integrity.lastCheck")
        .cloned()
        .unwrap_or_default();
    let state = vacuum::load(db, &config)?;
    let ran = state["lastRunAt"]
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true));
    config["location"] =
        json!({"databasePath":file,"dataDir":dir,"walSizeBytes":wal,"schemaVersion":version});
    config["stats"] = json!({"databaseSizeBytes":pages*size,"pageCount":pages,"freelistCount":number(db,"freelist_count")?,
        "lastVacuumAt":ran,"lastOptimizationAt":null,"integrityCheck":last["status"],"lastIntegrityCheckAt":last["checkedAt"],
        "autoVacuumDrift":state["autoVacuumDrift"],"lastReclaimedPages":state["lastReclaimedPages"]});
    Ok(config)
}
fn snapshot(db: &Connection, dir: &Path, reason: &str, keep: usize) -> Result<()> {
    let folder = dir.join("backups");
    fs::create_dir_all(&folder)?;
    backup::snapshot(db, &folder, reason)?;
    let mut copies = Vec::new();
    for item in fs::read_dir(folder)? {
        let item = item?;
        let name = item.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix(reason))
            .and_then(|s| s.strip_prefix('-'))
            .and_then(|s| s.strip_suffix(".sqlite"))
        else {
            continue;
        };
        if uuid::Uuid::parse_str(id).is_ok() && item.file_type()?.is_file() {
            copies.push((item.metadata()?.modified()?, item.path()));
        }
    }
    copies.sort_by(|a, b| b.cmp(a));
    for (_, path) in copies.into_iter().skip(keep.max(1)) {
        fs::remove_file(path)?;
    }
    Ok(())
}
pub(super) fn pre_write(db: &Connection, dir: &Path) -> Result<()> {
    let keep = read(db)?["backup"]["keepLastNBackups"]
        .as_u64()
        .unwrap_or(3) as usize;
    snapshot(db, dir, "pre-write", keep)
}
fn save(db: &Connection, dir: &Path, patch: Value) -> Result<()> {
    let mut config = read(db)?;
    pre_write(db, dir)?;
    for (section, fields) in patch.as_object().unwrap() {
        for (field, value) in fields.as_object().unwrap() {
            config[section][field] = value.clone();
        }
    }
    if patch.get("optimization").is_some() {
        vacuum::configure(db, &config)?;
        cache_size(db, &config)?;
    }
    let tx = db.unchecked_transaction()?;
    for (section, fields) in patch.as_object().unwrap() {
        for (field, value) in fields.as_object().unwrap() {
            native::put(&tx, NS, &format!("{section}.{field}"), value)?;
            match (section.as_str(), field.as_str()) {
                ("logs", "callLogPipelineEnabled") => {
                    native::put(&tx, "settings", "call_log_pipeline_enabled", value)?
                }
                ("logs", "detailedLogsEnabled") => {
                    native::put(&tx, "settings", "detailed_logs_enabled", value)?
                }
                ("cache", _) => native::put(&tx, "settings", field, value)?,
                _ => {}
            }
        }
    }
    if patch.get("optimization").is_some() {
        vacuum::reschedule(&tx, &config)?;
    }
    tx.commit()?;
    Ok(())
}
async fn settings(State(app): State<App>, method: Method, uri: Uri, body: Bytes) -> Response {
    let details = method == Method::GET
        && uri
            .query()
            .is_some_and(|q| q.split('&').any(|k| k == "maintenance=1"));
    let dir = app.server.as_ref().unwrap().data.clone();
    let patch = if method == Method::GET {
        None
    } else {
        let Ok(raw) = serde_json::from_slice(&body) else {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":"Failed to update database settings"})),
            )
                .into_response();
        };
        match validate::patch(raw) {
            Ok(v) => Some(v),
            Err(issues) => return validation::invalid(issues),
        }
    };
    app.store
        .exclusive(move |db| {
            if let Some(patch) = patch {
                save(db, &dir, patch)?;
            }
            let mut data = view(db, &dir)?;
            if details {
                data["maintenance"] = cleanup::status(db, &dir)?;
            }
            Ok(Json(data).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

fn stats(db: &Connection) -> Result<Value> {
    let pages = number(db, "page_count")?;
    let size = number(db, "page_size")?;
    let names=db.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
        .query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut sizes = std::collections::HashMap::<String, i64>::new();
    if let Ok(mut stmt) = db.prepare("SELECT name,sum(pgsize) FROM dbstat GROUP BY name") {
        for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (table, bytes) = row?;
            sizes.insert(table, bytes);
        }
    }
    let mut tables = Vec::new();
    for name in names {
        let quoted = name.replace('"', "\"\"");
        let count: i64 = db.query_row(&format!("SELECT count(*) FROM \"{quoted}\""), [], |r| {
            r.get(0)
        })?;
        tables.push(json!({"name":name,"rowCount":count,"size":sizes.get(&name).copied().unwrap_or_default()}));
    }
    let indexes = native::rows(
        db,
        "SELECT name,tbl_name AS table_name FROM sqlite_schema WHERE type='index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        [],
    )?;
    Ok(
        json!({"totalSize":pages*size,"pageSize":size,"pageCount":pages,"cacheSize":number(db,"cache_size")?,"tables":tables,"indexes":indexes}),
    )
}
fn integrity(db: &Connection) -> Result<Value> {
    let check = db.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0));
    let status = if check.as_deref() == Ok("ok") {
        "ok"
    } else {
        "error"
    };
    let checked = timestamp();
    native::put(
        db,
        NS,
        "integrity.lastCheck",
        &json!({"status":status,"checkedAt":checked}),
    )?;
    Ok(json!({"integrityCheck":status,"lastIntegrityCheckAt":checked}))
}
pub(crate) fn health(db: &Connection, dir: &Path, repair: bool) -> Result<Value> {
    let mut issues = Vec::new();
    let mut repaired = 0;
    let mut backed = false;
    let mut healthy = true;
    if repair {
        let lines = db
            .prepare("PRAGMA integrity_check")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !lines.is_empty()
            && lines.iter().all(|line| {
                line.contains("missing from index") || line.contains("wrong # of entries in index")
            })
        {
            snapshot(db, dir, "pre-repair", 3)?;
            backed = true;
            db.execute_batch("REINDEX;")?;
            if db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok" {
                repaired = lines.len();
            }
        }
        if repaired == 0 && lines.iter().any(|s| s != "ok") {
            healthy = false;
            issues.push(json!({"type":"integrity","severity":"error","message":"SQLite integrity check failed"}));
        }
    }
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        healthy = false;
        issues.push(
            json!({"type":"foreign_key","severity":"error","message":"Foreign key inconsistency"}),
        );
    }
    Ok(
        json!({"isHealthy":healthy,"issues":issues,"repairedCount":repaired,"backupCreated":backed,
        "autoRepair":repair,"checkedAt":timestamp(),"driver":{"name":"rusqlite","degraded":false}}),
    )
}
async fn diagnostics(State(app): State<App>, uri: Uri, method: Method) -> Response {
    let dir = app.server.as_ref().unwrap().data.clone();
    app.store
        .run(move |db| {
            let result = match uri.path() {
                "/api/settings/database/refresh-stats" => {
                    json!({"success":true,"stats":stats(db)?})
                }
                "/api/settings/database/integrity-check" => integrity(db)?,
                _ => health(db, &dir, method == Method::POST)?,
            };
            Ok(Json(result).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
