use super::*;
use rusqlite::params;

// All identifiers are compile-time constants. Epoch milliseconds and ISO
// timestamps coexist in databases migrated from the dashboard.
const RULES: &[(&str, &str, &str)] = &[
    (
        "conversation_turn_nodes",
        "last_seen_at",
        "conversationTurnNodes",
    ),
    (
        "agentic_conversations",
        "last_seen_at",
        "conversationTurnNodes",
    ),
    ("agent_session_messages", "timestamp", "usageHistory"),
    ("quota_snapshots", "created_at", "quotaSnapshots"),
    ("compression_analytics", "timestamp", "compressionAnalytics"),
    (
        "compression_engine_breakdown",
        "timestamp",
        "compressionAnalytics",
    ),
    (
        "compression_run_telemetry",
        "timestamp",
        "compressionRunTelemetry",
    ),
    (
        "compression_cache_stats",
        "created_at",
        "compressionCacheStats",
    ),
    ("mcp_tool_audit", "created_at", "mcpAudit"),
    ("config_audit_log", "timestamp", "configAudit"),
    ("native_audit", "created", "configAudit"),
    ("native_quota_audit", "created", "configAudit"),
    ("a2a_task_events", "created_at", "a2aEvents"),
    ("xp_audit_log", "created_at", "xpAuditLog"),
    ("memories", "updated_at", "memoryEntries"),
    ("domain_cost_history", "timestamp", "domainCostHistory"),
    ("ccr_blocks", "expires_at", ""),
    ("quota_consumption", "updated_at", ""),
    ("quota_percent_ledger", "updated_at", ""),
    ("quota_percent_ledger_tokens", "updated_at", ""),
    ("exclusive_connection_leases", "ended_at", "callLogs"),
    (
        "provider_quota_reset_events",
        "window_resets_at",
        "callLogs",
    ),
    ("batches", "created_at", ""),
    ("files", "expires_at", ""),
    ("request_detail_logs", "timestamp", "callLogs"),
    ("call_logs_v1_legacy", "timestamp", "callLogs"),
    ("proxy_logs", "timestamp", "callLogs"),
    ("call_logs", "timestamp", "callLogs"),
    ("usage_history", "timestamp", "usageHistory"),
];
pub(super) fn tables() -> impl Iterator<Item = &'static str> {
    RULES.iter().map(|r| r.0)
}

fn days(config: &Value, section: &str, key: &str) -> Result<i64> {
    let n = config[section][key].as_i64().unwrap_or(0);
    anyhow::ensure!((1..=36500).contains(&n), "Invalid {section}.{key}");
    Ok(n)
}

#[derive(Default)]
pub(super) struct Batch {
    pub count: usize,
    pub files: Vec<String>,
    pub more: bool,
    pub stopped: bool,
}

pub(super) fn batch(
    db: &Connection,
    table: &str,
    now: i64,
    target: Option<u64>,
    config: &Value,
) -> Result<Batch> {
    let &(_, column, setting) = RULES.iter().find(|r| r.0 == table).unwrap();
    if !db.table_exists(None, table)? {
        return Ok(Batch::default());
    }
    if matches!(table, "batches" | "files") {
        return jobs_batch(db, table, now);
    }
    let mut age = if setting.is_empty() {
        0
    } else {
        days(config, "retention", setting)?
    };
    if table == "usage_history" {
        let enabled = config["aggregation"]["enabled"] == true;
        if enabled {
            age = age.min(days(config, "aggregation", "rawDataRetentionDays")?)
        }
        let count = usage::archive(
            db,
            now,
            age,
            enabled && config["aggregation"]["granularity"] == "hourly",
        )?;
        return Ok(Batch {
            count,
            more: count == BATCH,
            ..Default::default()
        });
    }
    if table == "domain_cost_history" {
        // Cost windows can span a full month, including a custom reset hour.
        age = age.max(32);
    }
    if table.starts_with("quota_") && setting.is_empty() {
        age = 60
    }
    let mut cutoff = now - age * DAY;
    if table == "agent_session_messages" {
        cutoff -= cutoff.rem_euclid(DAY)
    }

    if matches!(table, "call_logs" | "proxy_logs") {
        return logs(db, table, cutoff, now, target);
    }
    let guard=match table{
        "quota_percent_ledger"=>" AND (reset_at IS NULL OR reset_at<=(?1+60*86400)*1000)",
        "quota_percent_ledger_tokens"=>" AND NOT EXISTS (SELECT 1 FROM quota_percent_ledger b WHERE b.pool_id=quota_percent_ledger_tokens.pool_id AND b.connection_id=quota_percent_ledger_tokens.connection_id)",
        "domain_cost_history"=>" AND NOT EXISTS (SELECT 1 FROM domain_budgets b WHERE b.api_key_id=domain_cost_history.api_key_id
            AND b.last_budget_reset_at>0 AND domain_cost_history.timestamp>=b.last_budget_reset_at)",
        "exclusive_connection_leases"=>" AND state<>'ACTIVE'",
        "conversation_turn_nodes"=>" AND NOT EXISTS (SELECT 1 FROM agentic_conversations c
            WHERE c.id=conversation_turn_nodes.conversation_id AND (unixepoch(c.last_seen_at) IS NULL OR unixepoch(c.last_seen_at)>=?1))
            AND NOT EXISTS (SELECT 1 FROM conversation_turn_nodes t WHERE t.conversation_id=conversation_turn_nodes.conversation_id
              AND (unixepoch(t.last_seen_at) IS NULL OR unixepoch(t.last_seen_at)>=?1))",
        "agentic_conversations"=>" AND NOT EXISTS (SELECT 1 FROM conversation_turn_nodes n WHERE n.conversation_id=agentic_conversations.id)",
        "agent_session_messages"=>" AND NOT EXISTS (SELECT 1 FROM agent_sessions s WHERE s.id=agent_session_messages.session_id AND unixepoch(s.last_seen_at)>=?1)",
        "memories"=>" AND NOT coalesce(json_extract(CASE WHEN json_valid(metadata) THEN metadata END,'$.pinned'),0)",
        _=>"",
    };
    let predicate = match table {
        "domain_cost_history"
        | "compression_run_telemetry"
        | "ccr_blocks"
        | "quota_consumption"
        | "quota_percent_ledger"
        | "quota_percent_ledger_tokens" => {
            format!("{column}<?1*1000 AND typeof({column}) IN ('integer','real')")
        }
        _ => format!(
            "{column}<strftime('%Y-%m-%dT%H:%M:%fZ',?1,'unixepoch') AND unixepoch({column})<?1"
        ),
    };
    let query = format!(
        "DELETE FROM {table} WHERE rowid IN (SELECT rowid FROM {table} WHERE {predicate}{guard} LIMIT ?2)"
    );
    let count = db.execute(&query, params![cutoff, BATCH])?;
    Ok(Batch {
        count,
        more: count == BATCH,
        ..Default::default()
    })
}

fn logs(db: &Connection, table: &str, cutoff: i64, now: i64, target: Option<u64>) -> Result<Batch> {
    let calls = table == "call_logs";
    let limit = native::positive(
        if calls {
            "CALL_LOGS_TABLE_MAX_ROWS"
        } else {
            "PROXY_LOGS_TABLE_MAX_ROWS"
        },
        100000,
    );
    let tx = db.unchecked_transaction()?;
    let pressure = if let Some(n) = target {
        live_bytes(&tx)? > n
    } else {
        false
    };
    let over: usize = if pressure {
        BATCH
    } else {
        tx.query_row(
            &format!("SELECT max(count(*)-?1,0) FROM {table}"),
            [limit],
            |r| r.get(0),
        )?
    };
    // Retain the backing content for surviving turn trees, even under pressure.
    let guard = if calls {
        " AND NOT EXISTS (SELECT 1 FROM conversation_turn_nodes t WHERE t.last_correlation_id=call_logs.correlation_id)"
    } else {
        ""
    };
    let field = if calls { "artifact_relpath" } else { "NULL" };
    let query=format!("DELETE FROM {table} WHERE rowid IN (SELECT rowid FROM {table}
        WHERE timestamp<strftime('%Y-%m-%dT%H:%M:%fZ',?1,'unixepoch') AND unixepoch(timestamp)<?1{guard}
        ORDER BY timestamp LIMIT ?2) RETURNING {field}");
    let mut batch = Batch::default();
    {
        let mut stmt = tx.prepare_cached(&query)?;
        let mut rows = stmt.query(params![
            if over > 0 { now + 1 } else { cutoff },
            if over > 0 { over.min(BATCH) } else { BATCH }
        ])?;
        while let Some(row) = rows.next()? {
            batch.count += 1;
            if let Some(name) = row.get::<_, Option<String>>(0)? {
                batch.files.push(name)
            }
        }
    }
    if !batch.files.is_empty() {
        let mut check =
            tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM call_logs WHERE artifact_relpath=?)")?;
        let mut unused = vec![];
        for name in batch.files {
            if !check.query_row([&name], |r| r.get::<_, bool>(0))? {
                unused.push(name)
            }
        }
        batch.files = unused;
    }
    tx.commit()?;
    batch.more = batch.count == BATCH || (over > 0 && batch.count > 0);
    Ok(batch)
}

fn jobs_batch(db: &Connection, table: &str, now: i64) -> Result<Batch> {
    if !flags::enabled(db, "BATCH_AND_FILE_AUTO_CLEANUP_ENABLED", false)? {
        return Ok(Batch::default());
    }
    if table == "files" {
        let count=db.execute("UPDATE files SET deleted_at=?1,content=NULL WHERE rowid IN (
            SELECT rowid FROM files WHERE deleted_at IS NULL AND expires_at<?1 AND NOT EXISTS (
                SELECT 1 FROM batches b WHERE b.status NOT IN ('completed','failed','expired','cancelled')
                  AND (files.id=b.input_file_id OR files.id=b.output_file_id OR files.id=b.error_file_id)
            ) LIMIT ?2)",params![now,BATCH])?;
        return Ok(Batch {
            count,
            more: count == BATCH,
            ..Default::default()
        });
    }
    let days = env::var("OMNIROUTE_BATCH_RETENTION_DAYS")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(30);
    let tx = db.unchecked_transaction()?;
    let ids=tx.prepare("SELECT id FROM batches WHERE status IN ('completed','failed','cancelled','expired')
        AND coalesce(completed_at,failed_at,cancelled_at,expired_at,created_at)<?1 ORDER BY rowid LIMIT 16")?
        .query_map([now-i64::from(days)*DAY],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for id in &ids {
        jobs::delete_batch(&tx, id)?;
        anyhow::ensure!(
            !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM batches WHERE id=?)",
                [id],
                |r| r.get::<_, bool>(0)
            )?,
            "Batch cleanup made no progress"
        );
    }
    tx.commit()?;
    Ok(Batch {
        count: ids.len(),
        more: ids.len() == 16,
        ..Default::default()
    })
}
