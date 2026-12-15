use super::*;
use rusqlite::OptionalExtension;
fn configured(db: &Connection) -> Result<(u64, u64)> {
    let mut query = db.prepare_cached("SELECT value FROM key_value WHERE namespace=? AND key=?")?;
    let mut read = |namespace: &str, key: &str| -> Result<Value> {
        let raw: Option<String> = query.query_row([namespace, key], |r| r.get(0)).optional()?;
        Ok(raw
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default())
    };
    let positive = |v: &Value| v.as_u64().filter(|n| *n > 0);
    let dedicated = read("dbBackup", "maxFiles")?;
    let nested = read("databaseSettings", "backup.keepLastNBackups")?;
    let old = read("settings", "databaseSettings")?;
    let flat = read("databaseSettings", "keepLastNBackups")?;
    // Migration 046 seeded 3 for untouched installations. Only the legacy flat
    // entry needs this exception, an explicitly configured 3 is meaningful.
    let max = positive(&dedicated)
        .or_else(|| positive(&nested))
        .or_else(|| positive(&old["backup"]["keepLastNBackups"]))
        .or_else(|| positive(&flat).filter(|n| *n != 3))
        .unwrap_or(20);
    let days = read("dbBackup", "retentionDays")?.as_u64().unwrap_or(0);
    let configured = |name: &str| env::var(name).ok().filter(|s| !s.is_empty());
    let keep = configured("DB_BACKUP_MAX_FILES")
        .map_or(max, |s| s.parse().ok().filter(|n| *n > 0).unwrap_or(20));
    let days = configured("DB_BACKUP_RETENTION_DAYS").map_or(days, |s| s.parse().unwrap_or(0));
    Ok((keep, days))
}

pub(crate) fn summary(db: &Connection) -> Result<Value> {
    let (max, days) = configured(db)?;
    Ok(json!({"maxFiles":max,"days":days}))
}
pub(super) fn change(db: &Connection, dir: &Path, body: &[u8], cleanup: bool) -> Result<Response> {
    let Ok(Value::Object(v)) = serde_json::from_slice(body) else {
        return Ok(bad("Invalid JSON body"));
    };
    let tx = db.unchecked_transaction()?;
    for (key, stored, min, max) in [
        ("keepLatest", "maxFiles", 1, 200),
        ("retentionDays", "retentionDays", 0, 3650),
    ] {
        if let Some(n) = v.get(key) {
            if n.as_u64().is_none_or(|n| !(min..=max).contains(&n)) {
                return Ok(bad("Invalid backup retention settings"));
            }
            native::put(&tx, "dbBackup", stored, n)?;
        }
    }
    let (max, retention) = configured(&tx)?;
    let keep = v.get("keepLatest").and_then(Value::as_u64).unwrap_or(max);
    let days = v
        .get("retentionDays")
        .and_then(Value::as_u64)
        .unwrap_or(retention);
    tx.commit()?;
    if !cleanup {
        return Ok(
            Json(json!({"saved":true,"keepLatest":keep,"retentionDays":days})).into_response(),
        );
    }
    let mut files = vec![];
    for entry in fs::read_dir(dir)? {
        let e = entry?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !e.file_type()?.is_file() || !name.ends_with(".sqlite") || reason(&name).is_none() {
            continue;
        }
        let Ok(db) = Connection::open_with_flags(e.path(), OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            continue;
        };
        if db
            .prepare("SELECT id FROM provider_connections LIMIT 0")
            .is_err()
        {
            continue;
        }
        files.push((e.metadata()?.modified()?, e.path()));
    }
    files.sort_by(|a, b| b.cmp(a));
    let mut deleted = 0;
    for (idx, (mtime, path)) in files.iter().enumerate() {
        if idx < keep as usize
            && (days == 0
                || mtime.elapsed().unwrap_or_default().as_secs() <= days.saturating_mul(86400))
        {
            continue;
        }
        if ["-wal", "-shm", "-journal", ".lease"]
            .iter()
            .any(|ext| std::path::PathBuf::from(format!("{}{ext}", path.display())).exists())
        {
            continue;
        }
        fs::remove_file(path)?;
        deleted += 1;
    }
    Ok(Json(json!({"cleaned":true,"keepLatest":keep,"maxFiles":keep,"retentionDays":days,"deletedBackupFamilies":deleted,"deletedFiles":deleted,"keptBackupFamilies":files.len()-deleted})).into_response())
}
