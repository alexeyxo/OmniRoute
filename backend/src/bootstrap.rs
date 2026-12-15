use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use std::{env, fs, io::Write, path::Path};
pub(crate) const MIGRATIONS: &[(&str, &str, &str)] =
    include!(concat!(env!("OUT_DIR"), "/migrations.rs"));
pub struct Server {
    pub(crate) relay: crate::native::relay::Runtime,
    pub(crate) passkey_challenges: crate::auth::ceremony::Challenges,
    pub(crate) login_attempts: crate::auth::Attempts,
    pub(crate) conversations: crate::conversations::Pending,
    pub(crate) ccr: std::sync::Arc<crate::compression::ccr::Blocks>,
    pub(crate) compression_memo: std::sync::Arc<crate::compression::memo::Memo>,
    pub arena: crate::intelligence::Arena,
    pub health_history: std::sync::Arc<crate::resilience::History>,
    pub sign_ins: crate::native::SignIns,
    pub live: crate::native::live::Bus,
    pub fal: crate::native::FalSockets,
    pub combo_traces: crate::combo_trace::History,
    pub model_locks: std::sync::Arc<tokio::sync::Mutex<crate::resilience::model_locks::Locks>>,
    pub handoffs: crate::handoff::Pending,
    pub key_devices: crate::keys::devices::Tracker,
    pub devices: crate::oauth::Devices,
    pub vacuum_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    pub job_timers: [std::sync::Arc<tokio::sync::Notify>; 2],
    pub job_runs: crate::job_registry::Runs,
    pub active_exports: std::sync::Mutex<std::collections::HashSet<String>>,
    pub provider_stats_lock: tokio::sync::Mutex<()>,
    pub limits_lock: tokio::sync::Mutex<()>,
    pub refresh_locks: [tokio::sync::Mutex<()>; 64],
    pub cache: crate::cache::Cache,
    pub search: crate::search::Cache,
    pub signatures: std::sync::Arc<crate::signatures::Patterns>,
    pub tunnel: tokio::sync::Mutex<Option<crate::tunnel::Tunnel>>,
    pub update_lock: tokio::sync::Mutex<()>,
    pub sync_lock: tokio::sync::Mutex<()>,
    pub task_stats: crate::tasks::Stats,
    pub pace: crate::pace::Limits,
    pub(crate) admission: crate::pace::admission::Admission,
    pub provider_reports: crate::reports::ProviderReports,
    pub cli: std::sync::Mutex<()>,
    pub services: crate::native::services::Registry,
    pub video: crate::native::video::Cache,
    pub sync_requested: std::sync::atomic::AtomicBool,
    pub prices: crate::price_sync::Timers,
    pub shutdown: tokio::sync::watch::Sender<Option<crate::Shutdown>>,
    pub filter: tokio::sync::RwLock<crate::ip_filter::Filter>,
    pub streams: crate::agents::Streams,
    pub a2a_streams: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub sessions: crate::agents::Sessions,
    pub jwt: String,
    pub quota_reference_secret: String,
    pub storage: String,
    pub machine: String,
    pub port: u16,
    pub data: std::path::PathBuf,
    pub started: std::time::Instant,
}
fn secret(dir: &Path, var: &str, file: &str) -> Result<String> {
    if let Ok(s) = env::var(var)
        && !s.trim().is_empty()
    {
        return Ok(s);
    }
    let path = dir.join(file);
    if path.exists() {
        let s = fs::read_to_string(path)?;
        ensure!(s.trim().len() >= 32, "Invalid local secret file {file}");
        return Ok(s.trim().into());
    }
    let s = hex::encode(rand::random::<[u8; 32]>());
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .create_new(true)
        .write(true)
        .open(path)?
        .write_all(s.as_bytes())?;
    Ok(s)
}
// Retire only known non-unique, single-column indexes with an equivalent
// leading column on another full index. Keep idx_turn_nodes_conversation:
// tree pagination relies on its implicit rowid ordering.
fn remove_redundant_indexes(db: &Connection) -> Result<()> {
    let mut redundant = db.prepare(
        "WITH candidates AS (
           SELECT i.name, i.[unique] AS is_unique, i.origin
           FROM pragma_index_list(?1) i JOIN pragma_index_xinfo(i.name) x
           WHERE i.partial=0 AND x.seqno=0 AND x.name=?2 AND x.coll='BINARY'
         )
         SELECT EXISTS(SELECT 1 FROM candidates WHERE name=?3 AND origin='c'
             AND is_unique=0 AND (SELECT count(*) FROM pragma_index_info(?3))=1)
            AND EXISTS(SELECT 1 FROM candidates WHERE name<>?3)",
    )?;
    for (table, column, index) in [
        ("semantic_cache", "signature", "idx_sc_sig"),
        (
            "agentic_conversations",
            "fingerprint_hash",
            "idx_agentic_conversations_fingerprint",
        ),
        ("call_logs", "session_tag", "idx_cl_session_tag"),
    ] {
        if redundant.query_row([table, column, index], |r| r.get::<_, bool>(0))? {
            db.execute_batch(&format!("DROP INDEX {index}"))?;
        }
    }
    Ok(())
}

#[test]
fn only_redundant_standard_indexes_are_retired() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("
        CREATE TABLE semantic_cache(signature TEXT UNIQUE);
        CREATE INDEX idx_sc_sig ON semantic_cache(signature);
        CREATE TABLE call_logs(session_tag TEXT,timestamp TEXT);
        CREATE INDEX idx_cl_session_tag ON call_logs(session_tag);
        CREATE INDEX partial ON call_logs(session_tag,timestamp) WHERE timestamp IS NOT NULL;
        CREATE TABLE agentic_conversations(fingerprint_hash TEXT, last_seen_at TEXT);
        CREATE INDEX idx_agentic_conversations_fingerprint ON agentic_conversations(fingerprint_hash);
        CREATE INDEX recent ON agentic_conversations(fingerprint_hash,last_seen_at DESC);
    ")?;
    let exists = |name: &str| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name=?)",
            [name],
            |r| r.get::<_, bool>(0),
        )
    };
    remove_redundant_indexes(&db)?;
    assert!(!exists("idx_sc_sig")?);
    assert!(!exists("idx_agentic_conversations_fingerprint")?);
    assert!(exists("idx_cl_session_tag")?);
    db.execute_batch("CREATE INDEX full_time ON call_logs(session_tag,timestamp);
        CREATE UNIQUE INDEX idx_sc_sig ON semantic_cache(signature);
        CREATE INDEX idx_agentic_conversations_fingerprint ON agentic_conversations(fingerprint_hash,last_seen_at)")?;
    remove_redundant_indexes(&db)?;
    remove_redundant_indexes(&db)?;
    assert!(!exists("idx_cl_session_tag")?);
    assert!(exists("idx_sc_sig")? && exists("idx_agentic_conversations_fingerprint")?);
    Ok(())
}

// Refuse a different schema before enabling WAL or applying native migrations.
fn validate_schema(db: &Connection) -> Result<()> {
    let mut query = db
        .prepare("SELECT version, name FROM _omniroute_migrations")
        .context("Unknown database. Choose an empty DATA_DIR for the Rust server")?;
    let mut rows = query.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let version: String = row.get(0)?;
        let name: String = row.get(1)?;
        ensure!(
            MIGRATIONS
                .iter()
                .any(|&(v, n, _)| v == version && n == name),
            "Unsupported migration {version}. Choose an empty DATA_DIR for the Rust server"
        );
        count += 1;
    }
    ensure!(count > 0, "Unknown database. Choose an empty DATA_DIR");
    Ok(())
}

#[test]
fn rejects_foreign_schema() -> Result<()> {
    let db = Connection::open_in_memory()?;
    assert!(validate_schema(&db).is_err());
    db.execute_batch("CREATE TABLE _omniroute_migrations(version TEXT,name TEXT);")?;
    assert!(validate_schema(&db).is_err());
    db.execute(
        "INSERT INTO _omniroute_migrations VALUES (?,?)",
        [MIGRATIONS[0].0, MIGRATIONS[0].1],
    )?;
    validate_schema(&db)?;
    db.execute_batch("INSERT INTO _omniroute_migrations VALUES ('241','seen_models')")?;
    assert!(validate_schema(&db).is_err());
    Ok(())
}

pub(crate) fn ensure_call_columns(db: &Connection) -> Result<()> {
    for field in [
        "error TEXT",
        "response_body TEXT",
        "request_body TEXT",
        "error_summary TEXT",
        "combo_step_id TEXT",
        "combo_execution_key TEXT",
        "session_tag TEXT",
        "context_token_counts TEXT",
        "correlation_id TEXT",
        "native_run_hash TEXT",
        "native_context_tag TEXT",
        "tokens_cache_creation_5m INTEGER",
        "tokens_cache_creation_1h INTEGER",
        "cache_creation_tier_status TEXT",
        "cache_write_cost_usd REAL",
        "cache_write_priced_tokens INTEGER",
    ] {
        let (name, _) = field.split_once(' ').unwrap();
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('call_logs') WHERE name=?)",
            [name],
            |r| r.get::<_, bool>(0),
        )? {
            db.execute_batch(&format!("ALTER TABLE call_logs ADD COLUMN {field}"))?;
        }
    }
    db.execute_batch("CREATE INDEX IF NOT EXISTS idx_cl_combo_target ON call_logs(combo_name,combo_execution_key,timestamp)")?;
    db.execute_batch("CREATE INDEX IF NOT EXISTS idx_cl_native_run ON call_logs(native_run_hash) WHERE native_run_hash IS NOT NULL")?;
    Ok(())
}

fn migrate_codex_defaults(db: &Connection) -> Result<()> {
    use serde_json::{Value, json};
    let settings = crate::dashboard::values(db, "settings")?;
    let key = "codexConnectionDefaultsMigrationV1";
    if !settings.contains_key(key) {
        let legacy = settings.get("codexServiceTier").unwrap_or(&Value::Null);
        let decoded = legacy
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let tier = decoded.as_ref().unwrap_or(legacy);
        let fast = tier["enabled"] == true
            && matches!(
                tier["tier"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "" | "fast" | "priority"
            );
        let mut changed = Vec::new();
        let mut stmt = db.prepare(
            "SELECT id,provider_specific_data FROM provider_connections WHERE provider='codex'",
        )?;
        let connections = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, data) in connections {
            let Ok(mut data) = serde_json::from_str::<Value>(data.as_deref().unwrap_or("{}"))
            else {
                continue;
            };
            if !data.is_object() {
                continue;
            }
            let defaults = &mut data["requestDefaults"];
            if !defaults.is_object() && !defaults.is_null() {
                continue;
            }
            let before = defaults.clone();
            if defaults["reasoningEffort"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
            {
                defaults["reasoningEffort"] = json!("medium")
            }
            if fast
                && defaults["serviceTier"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
            {
                defaults["serviceTier"] = json!("priority")
            }
            if *defaults != before {
                db.execute(
                    "UPDATE provider_connections SET provider_specific_data=? WHERE id=?",
                    rusqlite::params![data.to_string(), id],
                )?;
                changed.push(id);
            }
        }
        crate::native::put(
            db,
            "settings",
            key,
            &json!({"updatedConnectionIds":changed,"completedAt":chrono::Utc::now(),"legacyFastEnabled":fast}),
        )?;
    }
    // Do not mark an existing live Codex account as refreshed by reading the embedded registry.
    if !settings.contains_key("codex_catalog_revalidated_version")
        && !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM provider_connections WHERE provider='codex')",
            [],
            |r| r.get::<_, bool>(0),
        )?
    {
        crate::native::put(
            db,
            "settings",
            "codex_catalog_revalidated_version",
            &json!(concat!("rust:", env!("CARGO_PKG_VERSION"))),
        )?;
    }
    Ok(())
}

pub fn init(dir: &Path, port: u16) -> Result<Server> {
    if !dir.exists() {
        let mut b = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.recursive(true).create(dir)?;
    }
    let path = dir.join("storage.sqlite");
    if path.exists() && path.metadata()?.len() != 0 {
        validate_schema(&Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)?;
    }
    let fresh = !path.exists() || path.metadata()?.len() == 0;
    let mut db = Connection::open(&path)?;
    if fresh {
        db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
    }
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
    let tx = db.transaction()?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS _omniroute_migrations(version TEXT PRIMARY KEY,name TEXT NOT NULL,applied_at TEXT NOT NULL DEFAULT(datetime('now')));")?;
    for &(version, name, sql) in MIGRATIONS {
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM _omniroute_migrations WHERE version=?)",
            [version],
            |r| r.get::<_, bool>(0),
        )? {
            continue;
        }
        let existing_order = version == "020"
            && tx.query_row(
                "SELECT count(*) FROM pragma_table_info('combos') WHERE name='sort_order'",
                [],
                |r| r.get::<_, bool>(0),
            )?;
        if !existing_order {
            tx.execute_batch(sql)
                .with_context(|| format!("migration {version} {name}"))?;
        }
        tx.execute(
            "INSERT INTO _omniroute_migrations(version,name) VALUES(?,?)",
            [version, name],
        )?;
    }
    ensure_call_columns(&tx)?;
    for name in ["last_ping_at", "last_pinged_reset_key"] {
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('provider_connections') WHERE name=?)",
            [name],
            |r| r.get::<_, bool>(0),
        )? {
            tx.execute_batch(&format!(
                "ALTER TABLE provider_connections ADD COLUMN {name} TEXT"
            ))?;
        }
    }
    crate::keys::templates::columns(&tx)?;
    for (table, fields) in [
        ("sync_tokens", &["expires_at TEXT", "issued_by TEXT"][..]),
        (
            "compression_analytics",
            &[
                "actual_prompt_tokens INTEGER",
                "actual_completion_tokens INTEGER",
                "actual_total_tokens INTEGER",
                "actual_cache_read_tokens INTEGER",
                "actual_cache_write_tokens INTEGER",
                "estimated_usd_saved REAL",
                "mcp_description_tokens_saved INTEGER DEFAULT 0",
                "multimodal_skip_count INTEGER DEFAULT 0",
                "receipt_source TEXT",
                "validation_fallback INTEGER DEFAULT 0",
                "output_mode TEXT",
                "compression_combo_id TEXT",
                "engine TEXT",
                "rtk_raw_output_pointer TEXT",
                "rtk_raw_output_bytes INTEGER",
                "rtk_raw_output_pointers TEXT",
                "rtk_raw_output_total_bytes INTEGER",
                "skip_reason TEXT",
            ][..],
        ),
        (
            "domain_budgets",
            &[
                "weekly_limit_usd REAL DEFAULT 0",
                "reset_interval TEXT DEFAULT 'daily'",
                "reset_time TEXT DEFAULT '00:00'",
                "budget_reset_at INTEGER",
                "last_budget_reset_at INTEGER",
                "warning_emitted_at INTEGER",
                "warning_period_start INTEGER",
            ][..],
        ),
        (
            "usage_history",
            &[
                "billing_team_id TEXT",
                "team_rollup_processed_at TEXT",
                "service_tier TEXT",
                "provider_cost_usd REAL",
                "calculated_cost_usd REAL",
            ][..],
        ),
        (
            "daily_team_usage_summary",
            &[
                "token_shapes_json TEXT",
                "successful_token_shapes_json TEXT",
            ][..],
        ),
        (
            "provider_connections",
            &[
                "last_used_at TEXT",
                "synced_models_at TEXT",
                "group TEXT",
                "max_concurrent INTEGER",
                "rate_limit_overrides_json TEXT",
                "quota_window_thresholds_json TEXT",
                "proxy_enabled INTEGER NOT NULL DEFAULT 1",
                "per_key_proxy_enabled INTEGER NOT NULL DEFAULT 0",
            ][..],
        ),
        (
            "skills",
            &[
                "mode TEXT NOT NULL DEFAULT 'auto'",
                "source_provider TEXT",
                "tags TEXT",
                "install_count INTEGER NOT NULL DEFAULT 0",
            ][..],
        ),
        ("proxy_logs", &["attempt_issue TEXT"][..]),
        (
            "proxy_registry",
            &["rotating_egress INTEGER NOT NULL DEFAULT 0"][..],
        ),
        (
            "api_keys",
            &[
                "key_hash TEXT",
                "usage_limit_enabled INTEGER NOT NULL DEFAULT 0",
                "daily_usage_limit_usd REAL",
                "weekly_usage_limit_usd REAL",
                "five_hour_usage_limit_usd REAL",
                "key_prefix TEXT",
                "source TEXT DEFAULT 'manual'",
                "allowed_quotas TEXT NOT NULL DEFAULT '[]'",
                "allowed_models TEXT DEFAULT '[]'",
                "allowed_connections TEXT DEFAULT '[]'",
                "no_log INTEGER NOT NULL DEFAULT 0",
                "auto_resolve INTEGER NOT NULL DEFAULT 0",
                "is_active INTEGER NOT NULL DEFAULT 1",
                "access_schedule TEXT",
                "max_requests_per_day INTEGER",
                "max_requests_per_minute INTEGER",
                "max_sessions INTEGER NOT NULL DEFAULT 0",
            ][..],
        ),
    ] {
        for field in fields {
            let (name, kind) = field.split_once(' ').unwrap();
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name=?)",
                [table, name],
                |r| r.get::<_, bool>(0),
            )? {
                tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN \"{name}\" {kind}"))?;
            }
        }
    }
    tx.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS idx_native_key_hash ON api_keys(key_hash) WHERE key_hash IS NOT NULL")?;
    tx.execute_batch("CREATE INDEX IF NOT EXISTS idx_usage_history_billing_team_time ON usage_history(billing_team_id,timestamp)")?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS native_oauth(state TEXT PRIMARY KEY,provider TEXT NOT NULL,challenge TEXT NOT NULL,expires INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS native_cost(usage_id INTEGER PRIMARY KEY REFERENCES usage_history(id) ON DELETE CASCADE,cost REAL);
    CREATE TABLE IF NOT EXISTS native_requests(key_id TEXT,session TEXT,at INTEGER NOT NULL);
    CREATE INDEX IF NOT EXISTS native_recent_conversations ON agentic_conversations(fingerprint_hash,last_seen_at DESC);
    CREATE INDEX IF NOT EXISTS native_turn_hash ON conversation_turn_nodes(content_hash);
    CREATE INDEX IF NOT EXISTS idx_cl_session_time ON call_logs(session_tag,timestamp);
    CREATE INDEX IF NOT EXISTS idx_cl_correlation_time ON call_logs(correlation_id,timestamp);
    CREATE INDEX IF NOT EXISTS native_requests_by_key ON native_requests(key_id,at);
    CREATE TABLE IF NOT EXISTS native_audit(id INTEGER PRIMARY KEY,method TEXT,path TEXT,status INTEGER,elapsed INTEGER,created TEXT DEFAULT(strftime('%Y-%m-%dT%H:%M:%fZ','now')));
    INSERT OR IGNORE INTO db_meta(key,value) VALUES('machineId',lower(hex(randomblob(16))));")?;
    tx.execute_batch(include_str!("../schema/usage_rollup.sql"))?;
    if fresh {
        for (alias, target) in [
            (
                "gemini-3.1-flash-lite-preview",
                "gemini/gemini-3.1-flash-lite",
            ),
            ("gemini-3.6-flash-low", "agy/gemini-3.6-flash-low"),
        ] {
            tx.execute("INSERT OR IGNORE INTO key_value(namespace,key,value) VALUES ('modelAliases',?1,json_quote(?2))",rusqlite::params![alias,target])?;
        }
    }
    if env::var("INITIAL_PASSWORD").is_ok_and(|s| !s.is_empty()) {
        tx.execute_batch("INSERT OR IGNORE INTO key_value(namespace,key,value) VALUES('settings','setupComplete','true'),('settings','requireLogin','true');")?;
    }
    let machine = tx.query_row("SELECT value FROM db_meta WHERE key='machineId'", [], |r| {
        r.get(0)
    })?;
    remove_redundant_indexes(&tx)?;
    migrate_codex_defaults(&tx)?;
    crate::job_registry::register(&tx)?;
    tx.commit()?;
    db.execute_batch(crate::cache::SCHEMA)?;
    db.execute_batch(crate::maintenance::SCHEMA)?;
    Ok(Server {
        passkey_challenges: Default::default(),
        relay: Default::default(),
        login_attempts: Default::default(),
        handoffs: Default::default(),
        key_devices: Default::default(),
        devices: Default::default(),
        vacuum_lock: Default::default(),
        job_timers: Default::default(),
        job_runs: Default::default(),
        active_exports: Default::default(),
        provider_stats_lock: Default::default(),
        limits_lock: Default::default(),
        video: Default::default(),
        refresh_locks: std::array::from_fn(|_| Default::default()),
        cache: Default::default(),
        search: Default::default(),
        signatures: Default::default(),
        tunnel: Default::default(),
        update_lock: Default::default(),
        sync_lock: Default::default(),
        task_stats: Default::default(),
        conversations: Default::default(),
        ccr: Default::default(),
        compression_memo: Default::default(),
        pace: Default::default(),
        admission: Default::default(),
        provider_reports: Default::default(),
        arena: Default::default(),
        health_history: Default::default(),
        sign_ins: Default::default(),
        live: Default::default(),
        fal: Default::default(),
        combo_traces: Default::default(),
        model_locks: Default::default(),
        cli: Default::default(),
        services: Default::default(),
        sync_requested: Default::default(),
        prices: Default::default(),
        shutdown: tokio::sync::watch::channel(None).0,
        filter: Default::default(),
        streams: Default::default(),
        a2a_streams: Default::default(),
        sessions: Default::default(),
        jwt: secret(dir, "JWT_SECRET", "session.key")?,
        quota_reference_secret: secret(dir, "API_KEY_SECRET", "quota-reference.key")?,
        storage: secret(dir, "STORAGE_ENCRYPTION_KEY", "storage.key")?,
        machine,
        port,
        data: dir.to_owned(),
        started: std::time::Instant::now(),
    })
}

#[test]
fn legacy_codex_defaults_preserve_existing_preferences() -> Result<()> {
    use serde_json::{Value, json};
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE key_value(namespace,key,value,PRIMARY KEY(namespace,key));
        CREATE TABLE provider_connections(id,provider,provider_specific_data);
        INSERT INTO provider_connections VALUES('old','codex',NULL),('manual','codex','{\"requestDefaults\":{\"reasoningEffort\":\"high\",\"serviceTier\":\"default\"}}'),('other','local',NULL);")?;
    crate::native::put(
        &db,
        "settings",
        "codexServiceTier",
        &json!("{\"enabled\":true,\"tier\":\"fast\"}"),
    )?;
    migrate_codex_defaults(&db)?;
    let read = || crate::dashboard::values(&db, "settings");
    let first = read()?;
    assert_eq!(
        first["codexConnectionDefaultsMigrationV1"]["updatedConnectionIds"],
        json!(["old"])
    );
    let data: String = db.query_row(
        "SELECT provider_specific_data FROM provider_connections WHERE id='old'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        serde_json::from_str::<Value>(&data)?["requestDefaults"],
        json!({"reasoningEffort":"medium","serviceTier":"priority"})
    );
    db.execute(
        "UPDATE provider_connections SET provider_specific_data=NULL WHERE id='old'",
        [],
    )?;
    migrate_codex_defaults(&db)?;
    assert_eq!(first, read()?);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM provider_connections WHERE provider_specific_data IS NULL",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        2
    );
    Ok(())
}
