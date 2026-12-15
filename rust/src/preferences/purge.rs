pub(super) mod reset;
use super::*;
use rusqlite::Connection;
use std::{
    fs,
    path::{Component, Path},
};

fn directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

// Only accept day/file pairs below the data directory. A restored database may
// contain foreign absolute paths, traversal components or links to other data.
pub(crate) fn remove_one(root: &Path, name: &str) -> bool {
    let mut parts = Path::new(name).components();
    let (Some(Component::Normal(day)), Some(Component::Normal(file)), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let folder = root.join(day);
    let artifact = folder.join(file);
    directory(root)
        && directory(&folder)
        && artifact.extension().is_some_and(|ext| ext == "json")
        && artifact.symlink_metadata().is_ok_and(|m| m.is_file())
        && fs::remove_file(artifact).is_ok()
}

fn purge_files(root: &Path) -> std::io::Result<usize> {
    match root.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
        Ok(m) if !m.is_dir() => return Err(std::io::Error::other("Invalid artifact directory")),
        _ => {}
    }
    let mut count = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        for file in fs::read_dir(entry.path())? {
            let file = file?;
            if file.file_type()?.is_file() && file.path().extension().is_some_and(|e| e == "json") {
                count += 1;
            }
        }
    }
    fs::remove_dir_all(root)?;
    Ok(count)
}

fn expired(db: &Connection, root: &Path) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    let days = database::retention(&tx)?;
    let mut files = vec![];
    let deleted;
    {
        let mut stmt=tx.prepare("DELETE FROM call_logs WHERE julianday(timestamp)<julianday('now')-? RETURNING artifact_relpath")?;
        let mut rows = stmt.query([days])?;
        let mut count = 0usize;
        while let Some(row) = rows.next()? {
            count += 1;
            if let Some(path) = row.get::<_, Option<String>>(0)? {
                files.push(path);
            }
        }
        deleted = count;
    }
    tx.commit()?;
    let artifacts = files.iter().filter(|name| remove_one(root, name)).count();
    Ok(Json(json!({"deleted":deleted,"deletedArtifacts":artifacts})).into_response())
}

pub(super) async fn handle(State(app): State<App>, uri: axum::http::Uri) -> Response {
    let root = app.server.as_ref().unwrap().data.join("call_logs");
    app.store
        .run(move |db| {
            let group = uri.path().rsplit('/').next().unwrap();
            if group == "purge-logs" {
                return expired(db, &root);
            }
            let mut errors = 0;
            let mut run = |sql: &str| {
                db.execute(sql, []).unwrap_or_else(|_| {
                    errors += 1;
                    0
                })
            };
            let combined = group == "purge-request-history";
            let mut body = match group {
                "purge-call-logs" | "purge-request-history" => {
                    let mut result = json!({"deleted":run("DELETE FROM call_logs")});
                    if combined {
                        result["deletedDetailedLogs"] =
                            json!(run("DELETE FROM request_detail_logs"));
                    }
                    result["deletedArtifacts"] = json!(purge_files(&root).unwrap_or_else(|_| {
                        errors += 1;
                        0
                    }));
                    result
                }
                "purge-detailed-logs" => json!({"deleted":run("DELETE FROM request_detail_logs")}),
                "purge-quota-snapshots" => json!({"deleted":run("DELETE FROM quota_snapshots")}),
                _ => return Ok(StatusCode::NOT_FOUND.into_response()),
            };
            body["errors"] = json!(errors);
            let status = if combined && errors > 0 {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::OK
            };
            Ok((status, Json(body)).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
