use super::*;

pub(super) fn format(r: &Row) -> rusqlite::Result<Value> {
    let mut v = json!({"object":"batch","request_counts":{
        "total":r.get::<_,i64>("request_counts_total")?,
        "completed":r.get::<_,i64>("request_counts_completed")?,
        "failed":r.get::<_,i64>("request_counts_failed")?
    }});
    for col in [
        "id",
        "endpoint",
        "input_file_id",
        "completion_window",
        "status",
        "output_file_id",
        "error_file_id",
        "model",
    ] {
        v[col] = json!(r.get::<_, Option<String>>(col)?);
    }
    for col in [
        "created_at",
        "in_progress_at",
        "expires_at",
        "finalizing_at",
        "completed_at",
        "failed_at",
        "expired_at",
        "cancelling_at",
        "cancelled_at",
    ] {
        v[col] = json!(r.get::<_, Option<i64>>(col)?);
    }
    for col in ["errors", "metadata", "usage"] {
        v[col] = r
            .get::<_, Option<String>>(col)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
    }
    Ok(v)
}
fn lookup(db: &Connection, owner: &Owner, id: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT * FROM batches WHERE id=?1 AND (?2 IS NULL OR api_key_id=?2)",
            params![id, owner.0],
            format,
        )
        .optional()?)
}
pub(super) async fn list(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    Query(q): Query<Params>,
) -> Response {
    app.store
        .run(move |db| Collection::Batches.list(db, &owner, &q))
        .await
        .unwrap_or_else(internal)
}
pub(super) async fn create(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    body: axum::body::Bytes,
) -> Response {
    let Ok(input) = serde_json::from_slice::<Value>(&body) else {
        return bad("Invalid JSON body");
    };
    if let Err(error) = validate::batch(&input) {
        return bad(&error);
    }
    app.store.run(move|db|{
        let id=make_id("batch_");
        let file=input["input_file_id"].as_str();
        let metadata=input.get("metadata").map(Value::to_string);
        let ttl=&input["output_expires_after"];
        let n=db.execute("INSERT INTO batches(id,endpoint,completion_window,status,input_file_id,created_at,metadata,api_key_id,output_expires_after_seconds,output_expires_after_anchor)
            SELECT ?1,?2,'24h','validating',id,unixepoch(),?3,?4,?5,?6 FROM files
            WHERE id=?7 AND deleted_at IS NULL AND (?4 IS NULL OR api_key_id=?4)",
            params![id,input["endpoint"].as_str(),metadata,owner.0,ttl["seconds"].as_f64().map(|v|v as i64),ttl["anchor"].as_str(),file])?;
        if n==0{return Ok(bad("Input file not found"));}
        Ok(ok(lookup(db,&owner,&id)?.ok_or_else(||anyhow::anyhow!("Batch not stored"))?))
    }).await.unwrap_or_else(internal)
}

pub(crate) fn delete(db: &Connection, id: &str) -> Result<usize> {
    let files = db.query_row(
        "SELECT input_file_id,output_file_id,error_file_id FROM batches WHERE id=?",
        [id],
        |r| Ok([r.get::<_, Option<String>>(0)?, r.get(1)?, r.get(2)?]),
    )?;
    db.execute("DELETE FROM batches WHERE id=?", [id])?;
    let mut deleted = 0;
    for file in files.into_iter().flatten() {
        deleted+=db.execute("UPDATE files SET deleted_at=unixepoch(),content=NULL WHERE id=?1 AND deleted_at IS NULL AND NOT EXISTS(
            SELECT 1 FROM batches WHERE input_file_id=?1 OR output_file_id=?1 OR error_file_id=?1)",[file])?;
    }
    Ok(deleted)
}
pub(super) async fn item(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    Path(id): Path<String>,
    method: Method,
) -> Response {
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        let Some(batch)=lookup(&tx,&owner,&id)? else{return Ok(missing("Batch not found"));};
        let state=batch["status"].as_str().unwrap_or_default();
        let terminal=matches!(state,"completed"|"cancelled"|"expired"|"failed");
        let result=match method{
            Method::DELETE if !terminal=>invalid(StatusCode::CONFLICT,"Only terminal batches can be deleted"),
            Method::DELETE=>{
                delete(&tx,&id)?;
                ok(json!({"id":id,"object":"batch","deleted":true}))
            }
            Method::POST if terminal=>bad(&format!("Batch {id} is already {state}")),
            Method::POST if state!="cancelling"=>{
                tx.execute("UPDATE batches SET status='cancelling',cancelling_at=unixepoch() WHERE id=?",[&id])?;
                ok(tx.query_row("SELECT * FROM batches WHERE id=?",[&id],format)?)
            }
            _=>ok(batch),
        };
        tx.commit()?;
        Ok(result)
    }).await.unwrap_or_else(internal)
}
pub(super) async fn sweep(State(app): State<App>, Extension(owner): Extension<Owner>) -> Response {
    let mut removed = 0;
    let mut files = 0;
    let mut more = false;
    for _ in 0..25 {
        let owner = owner.clone();
        let chunk=app.store.run(move|db|{
            let tx=db.unchecked_transaction()?;
            let ids=tx.prepare("SELECT id FROM batches WHERE status='completed' AND (?1 IS NULL OR api_key_id=?1) ORDER BY rowid LIMIT 201")?
                .query_map([owner.0],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut count=0;
            for id in ids.iter().take(200){count+=delete(&tx,id)?;}
            tx.commit()?;
            Ok((ids.len(),count))
        }).await;
        let (n, f) = match chunk {
            Ok(v) => v,
            Err(e) => return internal(e),
        };
        removed += n.min(200);
        files += f;
        more = n > 200;
        if !more {
            break;
        }
    }
    ok(json!({"deleted":true,"deletedBatches":removed,"deletedFiles":files,"hasMore":more}))
}
