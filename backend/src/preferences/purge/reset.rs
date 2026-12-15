use super::*;
use chrono::{SecondsFormat, Utc};
use rusqlite::types::Value as SqlValue;

// Same whitelisted columns and time units as RESET_TARGETS in db/cleanup.ts.
// Only tables present in the current schema participate. Counters follow books.
use Cutoff::*;
#[derive(Clone, Copy)]
enum Cutoff {
    Iso,
    Date,
    Hour,
    Millis,
    Seconds,
    Unbooked,
    AllOnly,
}
const TARGETS: &[(&str, &str, Cutoff, &str)] = &[
    ("usage_history", "timestamp", Iso, "deletedUsageHistory"),
    (
        "agent_session_messages",
        "timestamp",
        Iso,
        "deletedAgentSessionMessages",
    ),
    ("daily_usage_summary", "date", Date, "deletedDailySummary"),
    (
        "daily_team_usage_summary",
        "date",
        Date,
        "deletedDailyTeamSummary",
    ),
    (
        "hourly_usage_summary",
        "date_hour",
        Hour,
        "deletedHourlySummary",
    ),
    ("call_logs", "timestamp", Iso, "deletedCallLogs"),
    (
        "request_detail_logs",
        "timestamp",
        Iso,
        "deletedRequestDetailLogs",
    ),
    ("proxy_logs", "timestamp", Iso, "deletedProxyLogs"),
    ("relay_logs", "created_at", Seconds, "deletedRelayLogs"),
    (
        "compression_analytics",
        "timestamp",
        Iso,
        "deletedCompressionAnalytics",
    ),
    (
        "compression_engine_breakdown",
        "timestamp",
        Iso,
        "deletedCompressionEngineBreakdown",
    ),
    (
        "compression_run_telemetry",
        "timestamp",
        Millis,
        "deletedCompressionRunTelemetry",
    ),
    (
        "routing_decisions",
        "created_at",
        Iso,
        "deletedRoutingDecisions",
    ),
    (
        "quota_consumption",
        "updated_at",
        Millis,
        "deletedQuotaConsumption",
    ),
    (
        "quota_percent_ledger",
        "updated_at",
        Millis,
        "deletedQuotaPercentLedger",
    ),
    (
        "quota_percent_ledger_tokens",
        "updated_at",
        Unbooked,
        "deletedQuotaPercentLedgerTokens",
    ),
    (
        "conversation_turn_nodes",
        "last_seen_at",
        AllOnly,
        "deletedConversationTurnNodes",
    ),
    (
        "agentic_conversations",
        "last_seen_at",
        AllOnly,
        "deletedAgenticConversations",
    ),
    (
        "agent_sessions",
        "last_seen_at",
        AllOnly,
        "deletedAgentSessions",
    ),
];

const PERIODS: &[&str] = &["5m", "1h", "3h", "6h", "12h", "1d", "7d", "30d", "all"];
fn parse(raw: &[u8]) -> std::result::Result<Option<i64>, Value> {
    let body: Value = serde_json::from_slice(raw)
        .map_err(|_| json!({"field":"body","message":"Invalid JSON body"}))?;
    let kind = match &body {
        Value::Object(_) => None,
        Value::Array(_) => Some("array"),
        Value::Number(_) => Some("number"),
        Value::String(_) => Some("string"),
        Value::Bool(_) => Some("boolean"),
        Value::Null => Some("null"),
    };
    if let Some(kind) = kind {
        return Err(
            json!({"field":"","message":format!("Invalid input: expected object, received {kind}")}),
        );
    }
    match body["period"].as_str() {
        Some("all") => Ok(None),
        Some("5m") => Ok(Some(5)),
        Some("1h") => Ok(Some(60)),
        Some("3h") => Ok(Some(3 * 60)),
        Some("6h") => Ok(Some(6 * 60)),
        Some("12h") => Ok(Some(12 * 60)),
        Some("1d") => Ok(Some(24 * 60)),
        Some("7d") => Ok(Some(7 * 24 * 60)),
        Some("30d") => Ok(Some(30 * 24 * 60)),
        _ => Err(validation::choice("period", PERIODS)),
    }
}

fn reset(db: &Connection, root: &Path, minutes: Option<i64>) -> Result<Response> {
    let cutoff = Utc::now() - chrono::Duration::minutes(minutes.unwrap_or_default());
    let iso = cutoff.to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut result =
        json!({"deleted":0,"deletedCallLogArtifacts":0,"deletedTokenLedger":0,"errors":0});
    for &(_, _, _, field) in TARGETS {
        result[field] = json!(0);
    }
    let mut files = vec![];
    let tx = db.unchecked_transaction()?;
    let mut total = 0;
    for &(table, column, kind, field) in TARGETS {
        if !tx.table_exists(None, table)? {
            continue;
        }
        let n = if minutes.is_none() {
            tx.execute(&format!("DELETE FROM {table}"), [])?
        } else {
            let value: SqlValue = match kind {
                AllOnly => continue,
                Iso => iso.clone().into(),
                Date => iso[..10].to_owned().into(),
                Hour => cutoff.format("%F %H:00:00").to_string().into(),
                Seconds => cutoff.timestamp().into(),
                Millis | Unbooked => cutoff.timestamp_millis().into(),
            };
            let mut query = if matches!(kind, Iso) {
                format!("DELETE FROM {table} WHERE julianday({column}) < julianday(?)")
            } else {
                format!("DELETE FROM {table} WHERE {column} < ?")
            };
            if matches!(kind, Unbooked) {
                query.push_str(
                    " AND NOT EXISTS (SELECT 1 FROM quota_percent_ledger book
                    WHERE book.pool_id=quota_percent_ledger_tokens.pool_id
                    AND book.connection_id=quota_percent_ledger_tokens.connection_id)",
                );
            }
            if table == "call_logs" {
                let mut stmt=tx.prepare("SELECT artifact_relpath FROM call_logs WHERE julianday(timestamp) < julianday(?) AND artifact_relpath IS NOT NULL")?;
                files = stmt
                    .query_map([&value], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
            }
            tx.execute(&query, [value])?
        };
        total += n;
        result[field] = json!(n);
    }
    if tx.table_exists(None, "native_usage_rollup")? {
        tx.execute(
            "DELETE FROM native_usage_rollup WHERE ?1 IS NULL OR date(timestamp)<?1",
            [minutes.map(|_| &iso[..10])],
        )?;
    }
    tx.commit()?;
    // The upstream API counts the team summary in deleted but omits its field.
    result
        .as_object_mut()
        .unwrap()
        .remove("deletedDailyTeamSummary");
    result["deleted"] = json!(total);
    let mut status = StatusCode::OK;
    let removed = if minutes.is_some() {
        files.iter().filter(|name| remove_one(root, name)).count()
    } else {
        purge_files(root).unwrap_or_else(|_| {
            status = StatusCode::INTERNAL_SERVER_ERROR;
            result["errors"] = json!(1);
            0
        })
    };
    result["deletedCallLogArtifacts"] = json!(removed);
    Ok((status, Json(result)).into_response())
}

pub(in crate::preferences) async fn handle(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Response {
    let minutes = match parse(&body) {
        Ok(v) => v,
        Err(detail) => return validation::invalid(vec![detail]),
    };
    let root = app.server.as_ref().unwrap().data.join("call_logs");
    app.store
        .run(move |db| reset(db, &root, minutes))
        .await
        .unwrap_or_else(internal)
}
