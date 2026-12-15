mod archive;
mod upload;
use super::*;
use axum::{body::Bytes, http::Method};
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::Path};
use uuid::Uuid;
pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/db-backups",
            get(backups)
                .put(backups)
                .post(backups)
                .patch(backups)
                .delete(backups),
        )
        .route("/api/db-backups/export", get(backups))
        .route("/api/db-backups/exportAll", get(backups))
        .route(
            "/api/db-backups/import",
            post(import).layer(DefaultBodyLimit::max(100 * 1024 * 1024)),
        )
        .route("/api/settings/export-json", get(backups))
        .route("/api/settings/import-json", post(import))
        .route("/api/system/env/repair", get(env_plan).post(env_plan))
}
async fn env_plan(
    State(app): State<App>,
    method: Method,
    headers: axum::http::HeaderMap,
) -> Response {
    let apply = method == Method::POST;
    if apply && !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Sign in before changing .env");
    }
    match tokio::task::spawn_blocking(move || {
        let server = app.server.as_ref().unwrap();
        let _guard = server
            .cli
            .lock()
            .map_err(|_| anyhow::anyhow!("File lock unavailable"))?;
        let dir = env::var_os("OMNIROUTE_ENV_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| ".".into());
        repair(&dir, apply)
    })
    .await
    {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e.into()),
    }
}
fn write_new(path: &Path, data: &str) -> Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.create_new(true).write(true).open(path)?;
    f.write_all(data.as_bytes())?;
    f.sync_all()?;
    Ok(())
}
fn repair(dir: &Path, apply: bool) -> Result<Value> {
    let target = dir.join(".env");
    let example = dir.join(".env.example");
    for p in [&example, &target] {
        match fs::symlink_metadata(p) {
            Ok(meta) => ensure!(
                meta.is_file() && meta.len() <= 1024 * 1024,
                "Invalid environment file"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    let available = example.is_file();
    ensure!(!apply || available, "Missing .env.example");
    let created = !target.exists();
    let current = if created {
        String::new()
    } else {
        fs::read_to_string(&target)?
    };
    let mut missing = vec![];
    let mut additions = String::new();
    let template = if available {
        fs::read_to_string(example)?
    } else {
        String::new()
    };
    for line in template
        .lines()
        .skip_while(|s| !s.contains("OAUTH PROVIDER CREDENTIALS"))
        .take_while(|s| !s.contains("Provider User-Agent Overrides"))
    {
        let Some((name, _)) = line.trim().split_once('=') else {
            continue;
        };
        if name.contains("_OAUTH_")
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && env::var_os(name).is_none()
            && !current.lines().any(|l| {
                l.trim_start()
                    .trim_start_matches("export ")
                    .split_once('=')
                    .is_some_and(|(key, _)| key.trim() == name)
            })
            && !missing.iter().any(|n| n == name)
        {
            missing.push(name.to_owned());
            additions.push_str(line.trim());
            additions.push('\n');
        }
    }
    let mut backup = None;
    let mut added = 0;
    if apply && !missing.is_empty() {
        if !created {
            let path = dir.join(format!(".env.backup-{}", Uuid::new_v4()));
            write_new(&path, &current)?;
            backup = Some(path);
        }
        let tmp = dir.join(format!(".env.tmp-{}", Uuid::new_v4()));
        let result = (|| -> Result<()> {
            write_new(&tmp, &format!("{current}\n{additions}"))?;
            if created {
                fs::hard_link(&tmp, &target)?;
            } else {
                ensure!(
                    fs::read_to_string(&target)? == current,
                    "Environment file changed during repair"
                );
                fs::rename(&tmp, &target)?;
            }
            Ok(())
        })();
        let _ = fs::remove_file(tmp);
        result?;
        added = missing.len();
        missing.clear();
    }
    let mut result =
        json!({"created":created&&available,"missingKeys":missing,"missingCount":missing.len()});
    if apply {
        result["success"] = true.into();
        result["backupPath"] = json!(backup);
        result["added"] = added.into();
    } else {
        result["available"] = available.into();
        result["added"] = missing.len().into();
    }
    Ok(result)
}
pub(super) fn snapshot(db: &Connection, dir: &Path, reason: &str) -> Result<Value> {
    let id = format!("{reason}-{}.sqlite", Uuid::new_v4());
    let path = dir.join(&id);
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.create_new(true).write(true).open(&path)?;
    if let Err(e) = db.backup("main", &path, None) {
        let _ = fs::remove_file(path);
        return Err(e.into());
    }
    // Keep snapshots self-contained. Opening a WAL-mode backup read-only
    // to describe it otherwise leaves a pair of sidecars after rotation.
    {
        let copy = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        copy.execute_batch("PRAGMA journal_mode=DELETE;")?;
    }
    describe(&path)
}
fn reason(name: &str) -> Option<&'static str> {
    [
        "manual",
        "pre-restore",
        "pre-arena-elo-sync",
        "pre-write",
        "pre-repair",
        "automatic",
    ]
    .into_iter()
    .find(|kind| {
        name.strip_prefix(kind)
            .is_some_and(|rest| rest.starts_with('-'))
    })
}
fn describe(path: &Path) -> Result<Value> {
    let metadata = path.metadata()?;
    let id = path.file_name().unwrap().to_string_lossy();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let count: i64 = db.query_row("SELECT count(*) FROM provider_connections", [], |r| {
        r.get(0)
    })?;
    let created: chrono::DateTime<chrono::Utc> = metadata.modified()?.into();
    Ok(
        json!({"id":id,"filename":id,"reason":reason(&id).unwrap_or("manual"),"createdAt":created,"size":metadata.len(),"connectionCount":count}),
    )
}
mod retention;
pub(crate) use retention::summary as retention_summary;
async fn backups(
    headers: axum::http::HeaderMap,
    State(app): State<App>,
    uri: axum::http::Uri,
    method: Method,
    body: Bytes,
) -> Response {
    let server = app.server.as_ref().unwrap();
    if matches!(method, Method::PATCH | Method::DELETE) && !auth::valid(&app, &headers) {
        return error(StatusCode::FORBIDDEN, "Dashboard session required");
    }
    let dir = server.data.join("backups");
    let secrets = app.shared.clone().unwrap();
    let machine = server.machine.clone();
    let history = server.health_history.clone();
    app.store
        .exclusive(move |db| {
            ensure!(!dir.is_symlink(), "Unsafe backup path");
            fs::create_dir_all(&dir)?;
            if matches!(method, Method::PATCH | Method::DELETE) {
                return retention::change(db, &dir, &body, method == Method::DELETE);
            }
            if uri.path().ends_with("export-json") {
                return Ok((
                    [("content-disposition", "attachment; filename=omniroute.json")],
                    Json(portable(db, &secrets)?),
                )
                    .into_response());
            }
            if uri.path().ends_with("/export") || uri.path().ends_with("/exportAll") {
                let name = format!("omniroute-{}.sqlite", Uuid::new_v4());
                let tmp = dir.join(&name);
                let data = db
                    .backup("main", &tmp, None)
                    .map_err(anyhow::Error::from)
                    .and_then(|_| Ok(fs::read(&tmp)?));
                let _ = fs::remove_file(tmp);
                if uri.path().ends_with("exportAll") {
                    if uri.query() != Some("format=zip") {
                        return archive::full(db, &data?);
                    }
                    return Ok((
                        [
                            ("content-type", "application/zip"),
                            ("content-disposition", "attachment; filename=omniroute.zip"),
                        ],
                        zip_archive(data?, portable(db, &secrets)?)?,
                    )
                        .into_response());
                }
                return Ok((
                    [
                        ("content-type", "application/octet-stream".to_owned()),
                        ("cache-control", "no-cache, no-store".to_owned()),
                        (
                            "content-disposition",
                            format!("attachment; filename={name}"),
                        ),
                    ],
                    data?,
                )
                    .into_response());
            }
            if method == Method::PUT {
                let mut created = snapshot(db, &dir, "manual")?;
                created["created"] = true.into();
                return Ok(Json(created).into_response());
            }
            let mut items = vec![];
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let id = name.to_string_lossy();
                if entry.file_type()?.is_file() && reason(&id).is_some() && id.ends_with(".sqlite")
                {
                    items.push(describe(&entry.path())?);
                }
            }
            if method == Method::POST {
                let payload: Value = serde_json::from_slice(&body).unwrap_or_default();
                let Some(id) = payload["backupId"]
                    .as_str()
                    .filter(|id| items.iter().any(|v| v["id"] == *id))
                else {
                    return Ok(admin::missing());
                };
                let file = dir.join(id);
                let backup = Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                let check: String = backup.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
                let source: String = backup.query_row(
                    "SELECT value FROM db_meta WHERE key='machineId'",
                    [],
                    |r| r.get(0),
                )?;
                if check != "ok" || source != machine {
                    return Ok(bad("Invalid local backup"));
                }
                snapshot(db, &dir, "pre-restore")?;
                let mut dest = Connection::open_with_flags(
                    db.path().unwrap(),
                    OpenFlags::SQLITE_OPEN_READ_WRITE,
                )?;
                dest.restore("main", &file, None::<fn(rusqlite::backup::Progress)>)?;
                history.clear();
                dest.execute_batch(crate::cache::SCHEMA)?;
                dest.execute_batch(crate::maintenance::SCHEMA)?;
                dest.execute_batch(include_str!("../schema/native019_job_registry.sql"))?;
                dest.execute_batch(include_str!("../schema/native020_key_groups.sql"))?;
                dest.execute_batch(include_str!("../schema/native021_model_intelligence.sql"))?;
                dest.execute_batch(include_str!("../schema/native022_request_cost_ledger.sql"))?;
                dest.execute_batch(include_str!("../schema/native023_key_quota.sql"))?;
                dest.execute_batch(include_str!("../schema/native024_token_limits.sql"))?;
                dest.execute_batch(include_str!("../schema/native025_key_templates.sql"))?;
                crate::keys::templates::columns(&dest)?;
                bootstrap::ensure_call_columns(&dest)?;
                dest.execute_batch(include_str!("../schema/usage_rollup.sql"))?;
                db.execute_batch("DROP TABLE IF EXISTS temp.expired_usage")?;
                job_registry::register(&dest)?;
                let mut output = database_counts(&dest)?;
                output["success"] = json!(true);
                output["restored"] = json!(true);
                output["backupId"] = json!(id);
                return Ok(Json(output).into_response());
            }
            items.sort_by(|a, b| b["createdAt"].as_str().cmp(&a["createdAt"].as_str()));
            Ok(Json(json!({"backups":items})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

// Validate before accepting indexed credentials from a backup. Legacy plaintext
// rows get the same encryption and lookup fields as newly issued keys.
fn normalize_key(row: &mut Value, secrets: &Secrets) -> Result<()> {
    let stored = row["key"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing API key"))?;
    let raw = secrets.decode(stored.to_owned())?;
    ensure!(
        !raw.is_empty() && !raw.starts_with("enc:"),
        "Invalid API key"
    );
    let hash = keys::secret::fingerprint(&raw);
    ensure!(
        row["keyHash"].is_null() || row["keyHash"] == hash,
        "Invalid API key fingerprint"
    );
    if !stored.starts_with("enc:v1:") {
        row["key"] = secrets.encode(&raw)?.into();
    }
    row["keyHash"] = hash.into();
    row["keyPrefix"] = raw.chars().take(12).collect::<String>().into();
    Ok(())
}
fn portable(db: &Connection, secrets: &Secrets) -> Result<Value> {
    let mut settings = dashboard::values(db, "settings")?;
    settings.retain(|key, value| portable_setting(key, value));
    let mut accounts = native::rows(db, "SELECT * FROM provider_connections", [])?;
    let account_secrets = native::rows(
        db,
        "SELECT id,api_key AS credential,access_token AS oauth_access,refresh_token AS oauth_refresh FROM provider_connections",
        [],
    )?;
    for account in &mut accounts {
        if let Some(row) = account_secrets.iter().find(|s| s["id"] == account["id"]) {
            for (source, field) in [
                ("credential", "apiKey"),
                ("oauthAccess", "accessToken"),
                ("oauthRefresh", "refreshToken"),
            ] {
                if let Some(v) = row[source].as_str().filter(|s| s.starts_with("enc:v1:")) {
                    account[field] = v.into()
                }
            }
        }
    }
    let mut keys = native::rows(db, "SELECT * FROM api_keys", [])?;
    for key in &mut keys {
        normalize_key(key, secrets)?;
    }
    Ok(
        json!({"teams":native::rows(db,"SELECT * FROM teams ORDER BY name COLLATE NOCASE",[])?,"apiKeyBillingTeamHistory":native::rows(db,"SELECT * FROM api_key_billing_team_history ORDER BY valid_from",[])?,"settings":settings,"providerConnections":accounts,"providerNodes":native::rows(db,"SELECT * FROM provider_nodes",[])?,"combos":dashboard::combo_rows(db)?,"apiKeys":keys,"_meta":{"exportedAt":chrono::Utc::now(),"version":"omniroute-rust-v1","credentials":"encrypted"}}),
    )
}
fn portable_setting(key: &str, value: &Value) -> bool {
    if key == "usageTokenBuffer" {
        return value.is_number();
    }
    let k = key.to_lowercase();
    if k.starts_with("oidc") || k.starts_with("entra") {
        return false;
    }
    ![
        "password",
        "requirelogin",
        "setupcomplete",
        "jwt",
        "secret",
        "token",
        "apikey",
        "oauth",
        "requireauthformodels",
        "sessionsvalidafter",
        "revokeddashboardsessions",
        "passkeymode",
        "dashboardmfa",
        "backupcodehashes",
        "mfaenabled",
        "mfabackupcodes",
    ]
    .iter()
    .any(|s| k.contains(s))
}
fn zip_archive(sqlite: Vec<u8>, data: Value) -> Result<Vec<u8>> {
    use std::io::{Cursor, Write};
    let mut zip = zip::ZipWriter::new(Cursor::new(vec![]));
    let options = zip::write::SimpleFileOptions::default().unix_permissions(0o600);
    zip.start_file("storage.sqlite", options)?;
    zip.write_all(&sqlite)?;
    zip.start_file("settings.json", options)?;
    zip.write_all(data.to_string().as_bytes())?;
    Ok(zip.finish()?.into_inner())
}
pub(super) fn camel(column: &str) -> String {
    let mut parts = column.split('_');
    let mut key = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let mut chars = part.chars();
        if let Some(c) = chars.next() {
            key.push(c.to_ascii_uppercase());
            key.push_str(chars.as_str())
        }
    }
    key
}
fn fields(db: &Connection, table: &str) -> Result<Vec<String>> {
    let mut statement = db.prepare("SELECT name FROM pragma_table_info(?,'main')")?;
    Ok(statement
        .query_map([table], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}
fn insert_json(db: &Connection, table: &str, row: &Value, secrets: &Secrets) -> Result<usize> {
    use rusqlite::types::Value as Sql;
    ensure!(
        row["id"].as_str().is_some_and(config::valid_name),
        "Invalid row id"
    );
    let mut columns = vec![];
    let mut values = vec![];
    for column in fields(db, table)? {
        let field = camel(&column);
        let value = if table == "combos" && column == "data" {
            row
        } else if let Some(v) = row.get(&field) {
            v
        } else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let sql = match value {
            Value::Bool(b) => Sql::Integer(i64::from(*b)),
            Value::Number(n) if n.is_i64() => Sql::Integer(n.as_i64().unwrap()),
            Value::Number(n) => Sql::Real(n.as_f64().unwrap_or_default()),
            Value::String(v)
                if matches!(
                    column.as_str(),
                    "api_key" | "access_token" | "refresh_token" | "id_token"
                ) =>
            {
                Sql::Text(secrets.encode(&secrets.decode(v.clone())?)?)
            }
            Value::String(v) => Sql::Text(v.clone()),
            _ => Sql::Text(value.to_string()),
        };
        columns.push(format!("\"{column}\""));
        values.push(sql);
    }
    let names = columns.join(",");
    let placeholders = vec!["?"; columns.len()].join(",");
    // JSON imports merge by id and never replace a live credential.
    Ok(db.execute(
        &format!("INSERT INTO {table} ({names}) VALUES({placeholders}) ON CONFLICT(id) DO NOTHING"),
        rusqlite::params_from_iter(values),
    )?)
}
fn import_json(db: &Connection, data: &Value, secrets: &Secrets) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    if let Some(settings) = data["settings"].as_object() {
        for (k, v) in settings {
            if portable_setting(k, v) {
                native::put(&tx, "settings", k, v)?
            }
        }
    }
    let mut output = json!({"success":true});
    for (key, table, field) in [
        ("providerNodes", "provider_nodes", "nodes"),
        ("providerConnections", "provider_connections", "connections"),
        ("combos", "combos", "combos"),
        ("apiKeys", "api_keys", "apiKeys"),
    ] {
        let mut count = 0;
        if let Some(rows) = data.get(key) {
            for row in rows
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("Expected array"))?
            {
                if table == "provider_nodes" {
                    let id = row["id"].as_str().unwrap_or_default();
                    ensure!(
                        id.starts_with("openai-compatible-")
                            || id.starts_with("anthropic-compatible-"),
                        "Invalid provider node"
                    );
                    ensure!(
                        row["baseUrl"]
                            .as_str()
                            .is_some_and(|s| reqwest::Url::parse(s)
                                .is_ok_and(|url| matches!(url.scheme(), "http" | "https"))),
                        "Invalid base URL"
                    );
                }
                if table == "api_keys" {
                    let mut key = row.clone();
                    normalize_key(&mut key, secrets)?;
                    count += insert_json(&tx, table, &key, secrets)?;
                } else {
                    count += insert_json(&tx, table, row, secrets)?;
                }
            }
        }
        output[field] = count.into();
    }
    tx.commit()?;
    Ok(output)
}
fn import_database(db: &Connection, file: &Path, secrets: &Secrets) -> Result<Value> {
    // Copy data into the locally migrated schema, never restore executable
    // schema objects from an upload. Authentication and host identity are local.
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON;")?;
    let mut uri = reqwest::Url::from_file_path(file.canonicalize()?)
        .map_err(|_| anyhow::anyhow!("Invalid import path"))?;
    uri.set_query(Some("mode=ro"));
    db.execute("ATTACH DATABASE ? AS incoming", [uri.as_str()])?;
    let check: String = db.query_row("PRAGMA incoming.quick_check", [], |r| r.get(0))?;
    ensure!(check == "ok", "Invalid SQLite image");
    // A native backup includes the external-content FTS index. Its shadow
    // tables are deliberately absent from the copy list. Only the local
    // triggers can populate the index from the restored memories.
    let unsupported: bool = db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM incoming.sqlite_schema s
           WHERE s.type = 'view'
              OR ((s.type = 'trigger' OR upper(s.sql) LIKE '%VIRTUAL TABLE%')
                AND NOT EXISTS(
                   SELECT 1 FROM main.sqlite_schema m
                   WHERE m.type = s.type AND m.name = s.name AND m.sql = s.sql
                     AND (m.type = 'trigger' OR (m.type = 'table' AND m.name = 'memory_fts'))
                ))
         )",
        [],
        |r| r.get(0),
    )?;
    ensure!(!unsupported, "Unsupported database schema");
    let tables = [
        "provider_nodes",
        "provider_connections",
        "api_keys",
        "key_groups",
        "group_model_permissions",
        "key_group_members",
        "teams",
        "quota_consumption",
        "provider_plans",
        "quota_pools",
        "quota_allocations",
        "quota_pool_connections",
        "quota_groups",
        "quota_allocation_model_caps",
        "quota_schedules",
        "quota_percent_ledger",
        "quota_percent_ledger_tokens",
        "api_key_billing_team_history",
        "daily_team_usage_summary",
        "daily_check_in_enabled_providers",
        "daily_check_in_attempts",
        "native_private_team_spend",
        "daily_usage_summary",
        "native_usage_rollup",
        "seen_models",
        "combos",
        "model_combo_mappings",
        "model_context_overrides",
        "model_capability_overrides",
        "reasoning_routing_rules",
        "leaderboard",
        "user_levels",
        "badge_definitions",
        "user_badges",
        "audit_log",
        "log_export_destinations",
        "jobs",
        "job_runs",
        "xp_audit_log",
        "xp_action_counts",
        "token_ledger",
        "invite_tokens",
        "community_servers",
        "key_value",
        "memories",
        "webhooks",
        "usage_history",
        "native_cost",
        "call_logs",
        "compression_analytics",
        "compression_engine_breakdown",
        "compression_run_telemetry",
        "native_route_events",
        "request_cost_ledger",
        "api_key_quota_limits",
        "api_key_quota_counters",
        "native_private_monthly_spend",
        "request_detail_logs",
        "proxy_registry",
        "proxy_assignments",
        "domain_budgets",
        "domain_budget_reset_logs",
        "domain_cost_history",
        "domain_fallback_chains",
        "registered_keys",
        "account_key_limits",
        "provider_key_limits",
        "quota_snapshots",
        "model_intelligence",
        "model_capabilities",
    ];
    let mut copy = vec![];
    for table in tables {
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM incoming.sqlite_schema WHERE name=? AND type='table')",
            [table],
            |r| r.get::<_, bool>(0),
        )? {
            ensure!(
                !matches!(
                    table,
                    "provider_nodes" | "provider_connections" | "api_keys" | "combos" | "key_value"
                ),
                "Missing table"
            );
            continue;
        }
        let columns = fields(db, table)?
            .into_iter()
            .filter(|col| {
                db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1,'incoming') WHERE name=?2)",
                    [table, col.as_str()],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap_or(false)
            })
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(",");
        ensure!(!columns.is_empty(), "Empty source table schema");
        copy.push((table, columns))
    }
    let tx = db.unchecked_transaction()?;
    tx.execute_batch("PRAGMA defer_foreign_keys=ON;DELETE FROM native_cost;DELETE FROM native_usage_rollup;DELETE FROM native_requests;DELETE FROM native_oauth;")?;
    let auth = " WHERE namespace<>'dashboardMfa' AND NOT (namespace='settings' AND (key LIKE 'oidc%' OR key LIKE 'entra%' OR key IN ('sessionsValidAfter','revokedDashboardSessions','passkeyMode','password','requireLogin','setupComplete','requireApiKey','requireAuthForModels')))
        AND NOT (namespace='feature_flags' AND key='REQUIRE_API_KEY')";
    for (table, _) in copy.iter().rev() {
        let condition = if *table == "key_value" { auth } else { "" };
        tx.execute(&format!("DELETE FROM main.{table}{condition}"), [])?;
    }
    for (table, columns) in copy {
        let condition = if table == "key_value" { auth } else { "" };
        tx.execute(&format!("INSERT INTO main.{table} ({columns}) SELECT {columns} FROM incoming.{table}{condition}"),[])?;
    }
    dashboard::values(&tx, "settings")?;
    dashboard::combo_rows(&tx)?;
    log_export::check_import(&tx, secrets)?;
    for mut key in native::rows(&tx, "SELECT id,key,key_hash,key_prefix FROM api_keys", [])? {
        normalize_key(&mut key, secrets)?;
        tx.execute(
            "UPDATE api_keys SET key=?,key_hash=?,key_prefix=? WHERE id=?",
            rusqlite::params![
                key["key"].as_str(),
                key["keyHash"].as_str(),
                key["keyPrefix"].as_str(),
                key["id"].as_str()
            ],
        )?;
    }
    tx.execute_batch(include_str!("../schema/native019_job_registry.sql"))?;
    job_registry::register(&tx)?;
    for row in native::rows(
        &tx,
        "SELECT api_key credential,access_token oauth,refresh_token refresh FROM provider_connections",
        [],
    )? {
        for name in ["credential", "oauth", "refresh"] {
            if let Some(v) = row[name].as_str() {
                secrets.decode(v.to_owned())?;
            }
        }
    }
    let mut output = database_counts(&tx)?;
    output["imported"] = json!(true);
    tx.commit()?;
    Ok(output)
}
fn database_counts(tx: &Connection) -> Result<Value> {
    let mut output = json!({});
    for (table, key) in [
        ("provider_connections", "connectionCount"),
        ("provider_nodes", "nodeCount"),
        ("combos", "comboCount"),
        ("api_keys", "apiKeyCount"),
    ] {
        output[key] = tx
            .query_row(&format!("SELECT count(*) FROM main.{table}"), [], |r| {
                r.get::<_, u64>(0)
            })?
            .into()
    }
    Ok(output)
}
async fn import(
    State(app): State<App>,
    uri: axum::http::Uri,
    request: axum::extract::Request,
) -> Response {
    let Ok((filename, bytes)) = upload::read(request, &app).await else {
        return bad("Invalid upload or missing file");
    };
    if uri.path().ends_with("/import") && !filename.ends_with(".sqlite") {
        return bad("Expected a .sqlite file");
    }
    let dir = app.server.as_ref().unwrap().data.join("backups");
    let secrets = app.shared.clone().unwrap();
    let data = if uri.path().ends_with("import-json") {
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return bad("Invalid JSON");
        };
        if ![
            "settings",
            "providerConnections",
            "providerNodes",
            "apiKeys",
            "combos",
        ]
        .iter()
        .any(|f| value.get(f).is_some())
        {
            return bad("Missing OmniRoute data");
        }
        Some(value)
    } else if bytes.starts_with(b"SQLite format 3\0") {
        None
    } else {
        return bad("Expected SQLite database");
    };
    let action = move |db: &Connection| -> Result<Response> {
        fs::create_dir_all(&dir)?;
        snapshot(db, &dir, "pre-restore")?;
        let result = if let Some(data) = data {
            import_json(db, &data, &secrets)
        } else {
            let tmp = dir.join(format!("incoming-{}.sqlite", Uuid::new_v4()));
            let mut opts = fs::OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            use std::io::Write;
            let result = opts
                .create_new(true)
                .write(true)
                .open(&tmp)
                .and_then(|mut f| f.write_all(&bytes))
                .map_err(anyhow::Error::from)
                .and_then(|_| import_database(db, &tmp, &secrets));
            let _ = db.execute("DETACH DATABASE incoming", []);
            let _ = fs::remove_file(tmp);
            result
        };
        Ok(match result {
            Ok(mut v) => {
                if v["imported"] == true {
                    v["filename"] = json!(filename);
                }
                Json(v).into_response()
            }
            Err(e) => {
                eprintln!("Import failure: {e}");
                bad("Incompatible backup, schema or encryption key")
            }
        })
    };
    app.store.exclusive(action).await.unwrap_or_else(internal)
}

#[test]
fn export_token_buffer_without_secrets() {
    assert!(portable_setting("usageTokenBuffer", &json!(42)));
    assert!(!portable_setting("usageTokenBuffer", &json!("not numeric")));
    assert!(!portable_setting("accessToken", &json!("private")));
    assert!(!portable_setting("accessToken", &json!(42)));
}
