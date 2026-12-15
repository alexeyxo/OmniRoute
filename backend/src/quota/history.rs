use super::*;

const ACTION: &str = "bankedReset.redeem";
pub(super) fn read(db: &Connection, query: &QueryMap) -> Result<Response> {
    let Some(limit) = query
        .get("limit")
        .map_or(Some(50.), |s| s.trim().parse::<f64>().ok())
        .filter(|n| n.fract() == 0. && (1.0..=200.).contains(n))
    else {
        return Ok(reject(
            400,
            "Invalid limit: expected an integer from 1 to 200.",
        ));
    };
    // The dashboard pages the general audit search, then keeps exact action matches.
    let mut entries=rows(db,"SELECT id,timestamp,target AS connection_id,status,details FROM
      (SELECT * FROM audit_log WHERE action LIKE '%'||?1||'%' ORDER BY timestamp DESC,id DESC LIMIT ?2)
      WHERE action=?1 ORDER BY timestamp DESC,id DESC",params![ACTION,limit as i64])?;
    for row in &mut entries {
        let details = row["details"]
            .as_str()
            .and_then(|v| serde_json::from_str::<Value>(v).ok())
            .unwrap_or_default();
        row.as_object_mut().unwrap().remove("details");
        for name in ["connectionId", "status"] {
            if row.get(name).is_none() {
                row[name] = Value::Null
            }
        }
        for name in ["provider", "creditType", "mode", "trigger", "reason"] {
            row[name] = json!(details[name].as_str())
        }
    }
    // The rolling counts are independent of the page size and omit unknown outcomes.
    let since =
        (Utc::now() - chrono::Duration::hours(24)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let counts=db.query_row("SELECT COUNT(*) FILTER(WHERE status='success'),COUNT(*) FILTER(WHERE status='failed'),COUNT(*) FILTER(WHERE status='dry-run') FROM audit_log WHERE action=? AND timestamp>=? AND datetime(timestamp) IS NOT NULL",[ACTION,&since],|r|Ok(json!({"success":r.get::<_,i64>(0)?,"failed":r.get::<_,i64>(1)?,"dryRun":r.get::<_,i64>(2)?})))?;
    Ok(ok(json!({"entries":entries,"counts24h":counts})))
}
