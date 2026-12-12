// A checkpoint enters processing before dispatch. After a crash it is unsafe
// to replay that request, even when the provider response was not persisted.
use super::*;
use axum::body::{Body, to_bytes};
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::collections::HashSet;
use tokio::time::{Instant, sleep};

const INTERRUPTED: &str = "Batch item was interrupted before its provider response was recorded; it was not replayed to avoid duplicate provider work.";
fn setting(name: &str, fallback: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(fallback)
}
pub(crate) fn start(app: &App) {
    let weak = Arc::downgrade(app);
    let mut stop = app.server.as_ref().unwrap().shutdown.subscribe();
    tokio::spawn(async move {
        let concurrency = setting("BATCH_MAX_CONCURRENT", 1).min(32) as usize;
        let delay =
            Duration::from_millis(setting("OMNIROUTE_BATCH_POLL_MS", 10_000).clamp(50, 3_600_000));
        let mut timer = tokio::time::interval_at(Instant::now() + delay, delay);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut running = FuturesUnordered::new();
        let mut active = HashSet::new();
        loop {
            tokio::select! {
                _=stop.changed()=>break,
                Some(id)=running.next(),if !running.is_empty()=>{active.remove(&id);},
                _=timer.tick()=>{
                    let Some(app)=weak.upgrade()else{break;};
                    let jobs=app.store.run(move|db|pending(db,concurrency)).await;
                    match jobs{
                        Ok(ids)=>for id in ids{
                            if active.len()>=concurrency { break; }
                            if active.insert(id.clone()){ running.push(run(app.clone(),id)); }
                        }
                        Err(e)=>eprintln!("Cannot poll batch queue: {e}"),
                    }
                }
            }
        }
    });
}
fn pending(db: &Connection, limit: usize) -> Result<Vec<String>> {
    db.execute_batch("UPDATE batches SET status='cancelled', cancelled_at=unixepoch() WHERE status='cancelling';
        UPDATE batches SET status='expired',expired_at=unixepoch() WHERE status='validating' AND created_at<unixepoch()-86400;
        UPDATE files SET deleted_at=unixepoch(),content=NULL WHERE deleted_at IS NULL AND expires_at<=unixepoch();")?;
    Ok(db.prepare("SELECT id FROM batches WHERE status IN ('validating','in_progress','finalizing') ORDER BY created_at,rowid LIMIT ?")?
        .query_map([limit],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?)
}
async fn run(app: App, id: String) -> String {
    if let Err(e) = process(&app, id.clone()).await {
        eprintln!("Batch {id} failed: {e}");
        let job = id.clone();
        if let Err(e) = app
            .store
            .run(move |db| fail(db, &job, "Batch processing failed", None))
            .await
        {
            eprintln!("Cannot record batch failure: {e}");
        }
    }
    id
}
fn fail(db: &Connection, id: &str, reason: &str, counts: Option<usize>) -> Result<()> {
    db.execute("UPDATE batches SET status='failed',failed_at=unixepoch(),errors=?1,
        request_counts_total=coalesce(?2,request_counts_total), request_counts_failed=coalesce(?2,request_counts_failed)
        WHERE id=?3 AND status IN ('validating','in_progress','finalizing')",
        params![json!([{"message":reason}]).to_string(),counts,id])?;
    Ok(())
}
struct Item {
    line: usize,
    custom: Option<String>,
    body: Value,
}
struct Work {
    id: String,
    owner: Owner,
    endpoint: String,
    items: Vec<Item>,
}
fn parse(content: &str, endpoint: &str, limit: usize) -> Result<Vec<Item>, (String, usize)> {
    let lines = content
        .split('\n')
        .map(|s| s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}'))
        .filter(|l| !l.is_empty());
    let count = lines.clone().count();
    if count > limit {
        return Err((
            format!("Batch has {count} items; MAX_BATCH_ITEMS limits batches to {limit} items"),
            count,
        ));
    }
    let mut items = Vec::with_capacity(count);
    for (index, text) in lines.enumerate() {
        let line = index + 1;
        let Ok(mut v) = serde_json::from_str::<Value>(text) else {
            return Err((format!("Line {line} is not valid JSON"), count));
        };
        let method = v["method"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("POST")
            .to_uppercase();
        if method != "POST" {
            return Err((
                format!("Line {line} uses unsupported method {method}; only POST is supported"),
                count,
            ));
        }
        if v["url"] != endpoint {
            let url = match v.get("url") {
                None => "undefined".into(),
                Some(Value::String(s)) => s.clone(),
                Some(x) => x.to_string(),
            };
            return Err((
                format!("Line {line} url {url} does not match batch endpoint {endpoint}"),
                count,
            ));
        }
        if !v["body"].is_object() {
            return Err((
                format!("Line {line} must include a JSON object body"),
                count,
            ));
        }
        let mut body = v["body"].take();
        if matches!(
            endpoint,
            "/v1/chat/completions" | "/v1/responses" | "/v1/completions"
        ) {
            body["stream"] = false.into();
        }
        items.push(Item {
            line,
            custom: v["custom_id"].as_str().map(String::from),
            body,
        });
    }
    Ok(items)
}
async fn prepare(app: &App, id: String) -> Result<Option<Work>> {
    let key = id.clone();
    let input=app.store.run(move|db|{
        Ok(db.query_row("SELECT b.endpoint,b.api_key_id,f.content,EXISTS(SELECT 1 FROM batch_item_checkpoints c WHERE c.batch_id=b.id)
            FROM batches b LEFT JOIN files f ON b.input_file_id=f.id AND f.deleted_at IS NULL AND (b.api_key_id IS NULL OR b.api_key_id=f.api_key_id)
            WHERE b.id=? AND b.status IN ('validating','in_progress','finalizing')",[key],
            |r|Ok((r.get::<_,String>(0)?,Owner(r.get(1)?),r.get::<_,Option<Vec<u8>>>(2)?,r.get::<_,bool>(3)?))).optional()?)
    }).await?;
    let Some((endpoint, owner, content, resume)) = input else {
        return Ok(None);
    };
    let Some(bytes) = content else {
        app.store
            .run(move |db| fail(db, &id, "Input file content not found", None))
            .await?;
        return Ok(None);
    };
    ensure!(
        validate::ENDPOINTS.contains(&endpoint.as_str()),
        "Unknown batch endpoint"
    );
    let target = endpoint.clone();
    let limit = if resume {
        usize::MAX
    } else {
        setting("MAX_BATCH_ITEMS", 100_000) as usize
    };
    let parsed = tokio::task::spawn_blocking(move || {
        parse(&String::from_utf8_lossy(&bytes), &target, limit)
    })
    .await?;
    let items = match parsed {
        Ok(items) => items,
        Err((message, count)) => {
            app.store
                .run(move |db| fail(db, &id, &message, (!resume).then_some(count)))
                .await?;
            return Ok(None);
        }
    };
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        if tx.execute("UPDATE batches SET status='in_progress',in_progress_at=coalesce(in_progress_at,unixepoch()),request_counts_total=? WHERE id=? AND status IN ('validating','in_progress','finalizing')",params![items.len(),id])?==0{return Ok(None);}
        {
            let mut seed=tx.prepare("INSERT OR IGNORE INTO batch_item_checkpoints(batch_id,line_number,custom_id,status,created_at,updated_at) VALUES (?,?,?,'pending',unixepoch(),unixepoch())")?;
            for item in &items{seed.execute(params![id,item.line,item.custom])?;}
        }
        tx.commit()?;
        Ok(Some(Work{id,owner,endpoint,items}))
    }).await
}
fn failed_item(custom: &Option<String>, message: &str) -> Value {
    json!({"id":format!("batch_req_{}",uuid::Uuid::new_v4().simple()),"custom_id":custom,
        "response":null,"error":{"message":message,"type":"batch_process_error"}})
}
fn success(item: &Value) -> bool {
    item["response"]["status_code"]
        .as_u64()
        .is_some_and(|v| v < 400)
        && item["response"]["body"]["error"].is_null()
}

async fn running(app: &App, id: &str) -> Result<bool> {
    let id = id.to_owned();
    app.store
        .run(move |db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM batches WHERE id=? AND status='in_progress')",
                [id],
                |r| r.get(0),
            )?)
        })
        .await
}
async fn dispatch(app: &App, work: &Work, item: &Item) -> Result<Option<Value>> {
    let started = Instant::now();
    let retry = Duration::from_millis(setting("BATCH_RETRY_DURATION_MS", 86_400_000));
    let base = setting("BATCH_BACKOFF_BASE_MS", 5000);
    let ceiling = setting("BATCH_BACKOFF_MAX_MS", 3_600_000);
    for attempt in 1..=200 {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(&work.endpoint)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&item.body)?))?;
        let mut denied = None;
        if let Some(key) = work.owner.0.clone() {
            match app.store.run(move |db| keys::batch_policy(db, key)).await? {
                Ok(policy) => {
                    req.extensions_mut().insert(policy);
                }
                Err(status) => {
                    denied = Some(error(status, "API key rejected or request limit reached"));
                }
            }
        }
        let denied_by_policy = denied.is_some();
        let response = async {
            let response = match denied {
                Some(response) => response,
                None => proxy::forward(State(app.clone()), req).await,
            };
            let status = response.status().as_u16();
            let after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| {
                    s.parse::<u64>()
                        .ok()
                        .map(|n| n.saturating_mul(1000))
                        .or_else(|| {
                            chrono::DateTime::parse_from_rfc2822(s).ok().map(|t| {
                                (t.timestamp_millis() - chrono::Utc::now().timestamp_millis())
                                    .max(0) as u64
                            })
                        })
                });
            let bytes = to_bytes(response.into_body(), 32 * 1024 * 1024).await?;
            let body = serde_json::from_slice::<Value>(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
            Ok::<_, anyhow::Error>((status, after, body))
        };
        let cancelled = async {
            loop {
                sleep(Duration::from_millis(250)).await;
                if !running(app, &work.id).await? {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        };
        let outcome = tokio::select! {
            result=tokio::time::timeout(Duration::from_secs(120),response)=>result,
            result=cancelled=>{ result?;return Ok(None); }
        };
        let (status, after, body) = match outcome {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => {
                return Ok(Some(failed_item(
                    &item.custom,
                    "Could not read provider response",
                )));
            }
            Err(_) => {
                return Ok(Some(failed_item(
                    &item.custom,
                    "Batch item dispatch timed out after 120000ms",
                )));
            }
        };
        if denied_by_policy
            || !matches!(status, 429 | 502 | 504)
            || attempt == 200
            || started.elapsed() >= retry
        {
            return Ok(Some(
                json!({"id":format!("req_{}",uuid::Uuid::new_v4().simple()),"custom_id":item.custom,"response":{"status_code":status,"body":body}}),
            ));
        }
        let delay = after.unwrap_or_else(|| {
            let maximum = ceiling.min(base.saturating_mul(1u64 << attempt.min(62)));
            (maximum as f64 * (0.8 + rand::random::<f64>() * 0.4)) as u64
        });
        let mut wait = Duration::from_millis(delay).min(retry.saturating_sub(started.elapsed()));
        while !wait.is_zero() {
            let part = wait.min(Duration::from_millis(500));
            sleep(part).await;
            wait -= part;
            if !running(app, &work.id).await? {
                return Ok(None);
            }
        }
    }
    unreachable!()
}
async fn process(app: &App, id: String) -> Result<()> {
    let Some(work) = prepare(app, id).await? else {
        return Ok(());
    };
    for item in &work.items {
        let id = work.id.clone();
        let line = item.line;
        let step=app.store.run(move|db|{
            let state:Option<String>=db.query_row("SELECT c.status FROM batch_item_checkpoints c
                    JOIN batches b ON b.id=c.batch_id WHERE c.batch_id=? AND line_number=? AND b.status='in_progress'",
                    params![id,line],|r|r.get(0)).optional()?;
            if state.as_deref()==Some("pending"){
                db.execute("UPDATE batch_item_checkpoints SET status='processing',updated_at=unixepoch() WHERE batch_id=? AND line_number=?",params![id,line])?;
            }
            Ok(state)
        }).await?;
        let result = match step.as_deref() {
            None => return Ok(()),
            Some("pending") => match dispatch(app, &work, item).await? {
                Some(v) => v,
                None => return Ok(()),
            },
            Some("processing") => failed_item(&item.custom, INTERRUPTED),
            Some("completed" | "errored") => continue,
            _ => anyhow::bail!("Unknown checkpoint"),
        };
        let id = work.id.clone();
        app.store.run(move|db|{
            let tx=db.unchecked_transaction()?;
            let ok=success(&result);
            let exception=result["response"].is_null();
            let encoded=result.to_string();
            tx.execute("UPDATE batch_item_checkpoints SET status=?1,result_json=?2,error_json=?3,updated_at=unixepoch() WHERE batch_id=?4 AND line_number=?5",
                params![if exception{"errored"}else{"completed"},(!exception).then_some(&encoded),exception.then_some(&encoded),id,line])?;
            tx.execute("UPDATE batches SET request_counts_completed=request_counts_completed+?1,request_counts_failed=request_counts_failed+?2,
                model=coalesce(model,?3) WHERE id=?4 AND status='in_progress'",
                params![ok,!ok,result["response"]["body"]["model"].as_str(),id])?;
            tx.commit()?;
            Ok(())
        }).await?;
    }
    let id = work.id;
    let owner = work.owner;
    app.store.run(move |db| finish(db, &id, &owner)).await
}
fn finish(db: &Connection, id: &str, owner: &Owner) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    if tx.execute("UPDATE batches SET status='finalizing',finalizing_at=unixepoch() WHERE id=? AND status='in_progress'",[id])?==0{return Ok(());}
    let (total,expiry):(usize,Option<i64>)=tx.query_row("SELECT request_counts_total,created_at+output_expires_after_seconds FROM batches WHERE id=?",[id],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let mut output = String::new();
    let mut errors = String::new();
    let (mut input, mut generated, mut reasoning) = (0u64, 0u64, 0u64);
    let (mut completed, mut failed) = (0usize, 0usize);
    let mut model = None;
    {
        let mut stmt=tx.prepare("SELECT coalesce(result_json,error_json) FROM batch_item_checkpoints WHERE batch_id=? ORDER BY line_number")?;
        for row in stmt.query_map([id], |r| r.get::<_, String>(0))? {
            let line = row?;
            let v: Value = serde_json::from_str(&line)?;
            let body = &v["response"]["body"];
            if model.is_none() {
                model = body["model"].as_str().map(String::from);
            }
            let usage = &body["usage"];
            input = input.saturating_add(
                ["prompt_tokens", "input_tokens", "total_tokens"]
                    .iter()
                    .find_map(|k| usage[*k].as_u64())
                    .unwrap_or_default(),
            );
            generated =
                generated.saturating_add(usage["completion_tokens"].as_u64().unwrap_or_default());
            reasoning = reasoning.saturating_add(
                usage["completion_tokens_details"]["reasoning_tokens"]
                    .as_u64()
                    .unwrap_or_default(),
            );
            let dest = if success(&v) {
                completed += 1;
                &mut output
            } else {
                failed += 1;
                &mut errors
            };
            if !dest.is_empty() {
                dest.push('\n');
            }
            ensure!(
                dest.len() + line.len() <= MAX_BYTES,
                "Batch output exceeds file limit"
            );
            dest.push_str(&line);
        }
    }
    ensure!(completed + failed == total, "Incomplete batch results");
    let write = |value: &str, kind: &str| -> Result<Option<String>> {
        if value.is_empty() {
            return Ok(None);
        }
        let name = format!("batch_{id}_{kind}.jsonl");
        let file = files::insert(
            &tx,
            owner,
            &name,
            "batch_output",
            "application/octet-stream",
            value.as_bytes(),
            Some(FILE_TTL),
        )?;
        if let Some(expiry) = expiry {
            tx.execute(
                "UPDATE files SET expires_at=? WHERE id=?",
                params![expiry, file],
            )?;
        }
        Ok(Some(file))
    };
    let out = write(&output, "output")?;
    let err = write(&errors, "error")?;
    let usage = json!({"input_tokens":input,"output_tokens":generated,"total_tokens":input.saturating_add(generated),
        "input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":reasoning}});
    tx.execute("UPDATE batches SET status='completed',completed_at=unixepoch(),output_file_id=?,error_file_id=?,model=?,usage=?,request_counts_completed=?,request_counts_failed=? WHERE id=?",
        params![out,err,model,usage.to_string(),completed,failed,id])?;
    tx.commit()?;
    Ok(())
}
