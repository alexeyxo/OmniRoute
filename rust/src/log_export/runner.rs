use super::*;
use anyhow::{Context, bail};
use std::time::Duration;

pub(super) fn client(timeout: u64) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(timeout))
        .build()?)
}
pub(super) async fn bounded(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut data = vec![];
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("Could not read response"))?
    {
        ensure!(
            data.len() + chunk.len() <= limit,
            "Response exceeds size limit"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}
fn config(app: &App, d: &Value) -> Result<Value> {
    let kind = d["type"].as_str().unwrap_or_default();
    let spec = &SPEC["configs"][kind];
    ensure!(
        spec.is_object(),
        "Unknown log export destination type \"{kind}\""
    );
    let mut config = d["config"].clone();
    for k in field_names(kind) {
        if let Some(v) = config[k].as_str().filter(|v| !v.is_empty()) {
            config[k] = json!(
                app.shared
                    .as_ref()
                    .context("Missing storage key")?
                    .decode(v.to_owned())
                    .context("Cannot decrypt destination configuration")?
            );
        }
    }
    let (cfg, issues) = validate::fields(&spec["fields"], &config);
    ensure!(
        issues.is_empty(),
        "Stored configuration for \"{}\" is invalid or incomplete",
        d["name"].as_str().unwrap_or_default()
    );
    Ok(cfg)
}
pub(super) async fn execute(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let row = app
        .store
        .run(move |db| Ok(read(db, Some(&id))?.pop()))
        .await;
    let d = match row {
        Ok(Some(v)) => v,
        Ok(None) => return missing(),
        Err(e) => return internal(e),
    };
    if uri.path().ends_with("/test") {
        let result = async {
            let cfg = config(&app, &d)?;
            if d["type"] == "otlp-http" {
                otlp::Collector::new(cfg)?.probe().await
            } else {
                bigquery::Warehouse::new(cfg)?.probe().await
            }
        }
        .await;
        return Json(match result {
            Ok(v) => v,
            Err(e) => json!({"ok":false,"detail":e.to_string()}),
        })
        .into_response();
    }
    match run(&app, d, false).await {
        Ok(result) => Json(json!({"result":result})).into_response(),
        Err(e) => internal(e),
    }
}
struct Active<'a>(&'a bootstrap::Server, String);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.active_exports.lock().unwrap().remove(&self.1);
    }
}
pub(super) async fn run(app: &App, d: Value, scheduled: bool) -> Result<Value> {
    let id = d["id"].as_str().context("Destination id")?.to_owned();
    let mut result = json!({"destinationId":id,"destinationName":d["name"],"type":d["type"],"exported":0,"batches":0,
    "cursorRowId":d["cursorRowId"],"pendingAfterRun":d["pending"],"success":true,"error":null,"skipped":false});
    let server = app.server.as_ref().context("Native server required")?;
    if !server.active_exports.lock().unwrap().insert(id.clone()) {
        result["skipped"] = json!(true);
        return Ok(result);
    }
    let _guard = Active(server, id.clone());
    // Re-read after acquiring the guard: a scheduled batch may have finished since listing.
    let key = id.clone();
    let fresh = app
        .store
        .run(move |db| {
            read(db, Some(&key))?
                .pop()
                .context("Log export destination not found")
        })
        .await?;
    result["cursorRowId"] = fresh["cursorRowId"].clone();
    result["pendingAfterRun"] = fresh["pending"].clone();
    if scheduled && fresh["enabled"] != true {
        result["skipped"] = json!(true);
        return Ok(result);
    }
    let outcome = drain(app, &fresh, &mut result).await;
    let message = outcome.err().map(|e| e.to_string());
    result["success"] = json!(message.is_none());
    result["error"] = json!(message);
    let cursor = result["cursorRowId"].as_i64().unwrap_or_default();
    let pending = app.store.run(move |db| {
        let status=if message.is_some(){"failure"}else{"success"};
        let stamp=Utc::now().to_rfc3339_opts(SecondsFormat::Millis,true);
        db.execute(
          "UPDATE log_export_destinations SET last_run_at=?1,last_status=?2,last_error=?3,updated_at=?1
            WHERE id=?4 AND updated_at=?5",
          params![stamp,status,message,id,fresh["updatedAt"].as_str()]
        )?;
        Ok(db.query_row("SELECT COUNT(*) FROM call_logs WHERE rowid>?",[cursor],|r|r.get::<_,i64>(0))?)
    }).await?;
    result["pendingAfterRun"] = json!(pending);
    Ok(result)
}

async fn drain(app: &App, d: &Value, out: &mut Value) -> Result<()> {
    let cfg = config(app, d)?;
    let id = d["id"].as_str().unwrap().to_owned();
    let mut cursor = d["cursorRowId"].as_i64().unwrap_or_default();
    let key = id.clone();
    let rev = d["updatedAt"].clone();
    let through = app
        .store
        .run(move |db| {
            let max = max_id(db)?;
            if cursor > max {
                let changed=db.execute(
                    "UPDATE log_export_destinations SET cursor_row_id=0 WHERE id=? AND cursor_row_id=? AND updated_at=?",
                    params![key,cursor,rev.as_str()],
                )?;
                ensure!(changed==1,"Destination changed during export");
            }
            Ok(max)
        })
        .await?;
    if cursor > through {
        cursor = 0
    }
    out["cursorRowId"] = json!(cursor);
    let batch = d["batchSize"].as_i64().unwrap_or(500).clamp(1, 10000);
    let mut left = d["maxRowsPerRun"].as_i64().unwrap_or(10000).max(batch);
    let bodies = d["includeBodies"] == true;
    let max_bytes = d["maxBodyBytes"].as_u64().unwrap_or(262144).min(5_000_000) as usize;
    let mut bq = None;
    let mut collector = None;
    if d["type"] == "otlp-http" {
        collector = Some(otlp::Collector::new(cfg)?)
    } else {
        bq = Some(bigquery::Warehouse::new(cfg)?)
    }
    while cursor < through && left > 0 {
        let limit = batch.min(left);
        let records = app
            .store
            .run(move |db| source::batch(db, cursor, through, limit, bodies, max_bytes))
            .await?;
        let Some(last) = records.last() else { break };
        let next = last["rowId"].as_i64().context("Missing log cursor")?;
        let count = records.len() as i64;
        let key = id.clone();
        let revision = d["updatedAt"].clone();
        if let Some(client) = &collector {
            client.send(&records).await?
        } else if let Some(client) = &mut bq {
            client.send(&records).await?
        } else {
            bail!("Unsupported destination")
        }
        // Compare-and-swap prevents a stale delivery from advancing a new configuration.
        app.store
            .run(move |db| {
                let changed=db.execute(
                "UPDATE log_export_destinations SET cursor_row_id=?,exported_total=exported_total+?
                 WHERE id=? AND cursor_row_id=? AND updated_at=?",
                params![next,count,key,cursor,revision.as_str()]
            )?;
                ensure!(changed == 1, "Destination changed during export");
                Ok(())
            })
            .await?;
        cursor = next;
        left -= count;
        out["exported"] = json!(out["exported"].as_i64().unwrap() + count);
        out["batches"] = json!(out["batches"].as_i64().unwrap() + 1);
        out["cursorRowId"] = json!(cursor);
    }
    Ok(())
}
