//! Offline import. Never open the TypeScript store for writes or replace a live store.
use crate::{bootstrap, dashboard::Secrets};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use std::{collections::BTreeMap, env, fs, io, path::Path};

fn check(db: &Connection) -> Result<()> {
    ensure!(
        db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok",
        "SQLite integrity check failed"
    );
    ensure!(
        !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "Inconsistent foreign keys"
    );
    Ok(())
}

fn convert(db: &mut Connection, secrets: &Secrets) -> Result<()> {
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON")?;
    let expected: BTreeMap<String, String> =
        serde_json::from_str(include_str!("../schema/typescript-3.8.56.json"))?;
    let tx = db.transaction()?;
    let actual = tx
        .prepare("SELECT version,name FROM _omniroute_migrations")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<String, String>>>()?;
    ensure!(
        actual == expected,
        "Expected the complete OmniRoute TypeScript 3.8.56 migration history"
    );
    check(&tx)?;
    // A wrong key should fail before the converted database is published.
    for sql in [
        "SELECT api_key FROM provider_connections UNION ALL SELECT access_token FROM provider_connections UNION ALL SELECT refresh_token FROM provider_connections",
        "SELECT key FROM api_keys",
    ] {
        let mut stmt = tx.prepare(sql)?;
        for row in stmt.query_map([], |r| r.get::<_, Option<String>>(0))? {
            if let Some(v) = row?.filter(|v| v.starts_with("enc:v1:")) {
                secrets
                    .decode(v)
                    .context("Check the original STORAGE_ENCRYPTION_KEY")?;
            }
        }
    }
    // Preserve every original table and the full migration history. Only
    // equivalent schema steps belong in the native bootstrap ledger.
    tx.execute_batch(
        "CREATE TABLE typescript_migrations AS SELECT * FROM _omniroute_migrations;
                      DELETE FROM _omniroute_migrations;",
    )?;
    for &(version, name, _) in bootstrap::MIGRATIONS {
        if expected.get(version).is_some_and(|n| n == name)
            || matches!(version, "native002" | "native003")
        {
            // The TS schema already includes compression combos and Radar.
            tx.execute(
                "INSERT INTO _omniroute_migrations(version,name) VALUES(?1,?2)",
                [version, name],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn import_typescript(source: &Path, destination: &Path) -> Result<()> {
    let from_stdin = source == Path::new("-");
    if !from_stdin {
        ensure!(source.is_file(), "Expected a TypeScript SQLite file");
        for suffix in ["-wal", "-journal"] {
            let mut sidecar = source.as_os_str().to_owned();
            sidecar.push(suffix);
            if Path::new(&sidecar).try_exists()? {
                ensure!(
                    fs::metadata(&sidecar)?.len() == 0,
                    "Database has a journal. Stop the writer and use sqlite3 .backup"
                );
            }
        }
    }
    ensure!(
        !destination.try_exists()?,
        "DATA_DIR already exists. Import into a new directory"
    );
    let key =
        env::var("STORAGE_ENCRYPTION_KEY").context("Set the original STORAGE_ENCRYPTION_KEY")?;
    ensure!(!key.trim().is_empty(), "Storage key is empty");
    let secrets = Secrets::new(Some(key))?;
    let parent = destination.parent().context("Missing parent directory")?;
    fs::create_dir_all(parent)?;
    let stage = parent.join(format!(".import-{}", uuid::Uuid::new_v4()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&stage)?;
    let result = (|| -> Result<()> {
        let path = stage.join("storage.sqlite");
        {
            // Only open the private copy with SQLite. A read-only WAL snapshot
            // can otherwise require write access next to the source for -shm.
            let mut dst = fs::File::create_new(&path)?;
            if from_stdin {
                io::copy(&mut io::stdin().lock(), &mut dst)?;
            } else {
                io::copy(&mut fs::File::open(source)?, &mut dst)?;
            }
            dst.sync_all()?;
            drop(dst);
            let mut db = Connection::open(&path)?;
            convert(&mut db, &secrets)?;
        }
        drop(bootstrap::init(&stage, 0)?);
        {
            let db = Connection::open(&path)?;
            check(&db)?;
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        }
        ensure!(
            !destination.try_exists()?,
            "Destination changed during import"
        );
        fs::rename(&stage, destination)?;
        println!(
            "Verified TypeScript 3.8.56 import into {}",
            destination.display()
        );
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_history_is_not_rewritten() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE _omniroute_migrations(version TEXT,name TEXT);
            INSERT INTO _omniroute_migrations VALUES('foreign','unknown');",
        )?;
        let secrets = Secrets::new(Some(uuid::Uuid::new_v4().to_string()))?;
        let err = convert(&mut db, &secrets).unwrap_err();
        assert!(err.to_string().contains("3.8.56"));
        assert!(
            db.prepare("SELECT 1 FROM _omniroute_migrations WHERE version='foreign'")?
                .exists([])?
        );
        Ok(())
    }

    #[test]
    fn rejects_journals_and_existing_destinations() -> Result<()> {
        let dir = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir)?;
        let source = dir.join("snapshot");
        fs::write(&source, b"")?;
        assert!(
            import_typescript(&source, &dir)
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );
        fs::write(dir.join("snapshot-wal"), b"dirty")?;
        let dest = dir.join("new");
        assert!(
            import_typescript(&source, &dest)
                .unwrap_err()
                .to_string()
                .contains("journal")
        );
        assert!(!dest.exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
