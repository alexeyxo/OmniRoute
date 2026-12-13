use super::*;
fn setting(db: &Connection, key: &str, env_key: &str, default: u64) -> Result<u64> {
    let s: Option<String> = db.query_row(
        "SELECT max(value) FROM key_value WHERE namespace='dbBackup' AND key=?",
        [key],
        |r| r.get(0),
    )?;
    Ok(env::var(env_key)
        .ok()
        .or(s)
        .and_then(|s| s.parse().ok())
        .unwrap_or(default))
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
    let keep = v
        .get("keepLatest")
        .and_then(Value::as_u64)
        .unwrap_or(setting(&tx, "maxFiles", "DB_BACKUP_MAX_FILES", 20)?)
        .clamp(1, 200);
    let days = v
        .get("retentionDays")
        .and_then(Value::as_u64)
        .unwrap_or(setting(
            &tx,
            "retentionDays",
            "DB_BACKUP_RETENTION_DAYS",
            0,
        )?)
        .min(3650);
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
            && (days == 0 || mtime.elapsed().unwrap_or_default().as_secs() <= 86400 * days)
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
