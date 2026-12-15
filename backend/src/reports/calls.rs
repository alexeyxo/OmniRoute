use super::*;

fn view(row: &Value) -> Value {
    json!({
        "id":row["id"], "timestamp":row["timestamp"],"method":row["method"],"path":row["path"],
        "status":row["status"],"model":row["model"],"requestedModel":row["requestedModel"],
        "provider":row["provider"],"account":row["account"],"duration":row["duration"],
        "tokens":{"in":row["tokensIn"].as_u64().unwrap_or_default(),"out":row["tokensOut"].as_u64().unwrap_or_default(),
            "cacheRead":row["tokensCacheRead"],"cacheWrite":row["tokensCacheCreation"],"reasoning":row["tokensReasoning"]},
        "sourceFormat":row["sourceFormat"],"targetFormat":row["targetFormat"],"error":row["error"],
        "comboName":row["comboName"],"comboStepId":row["comboStepId"],"comboExecutionKey":row["comboExecutionKey"],"apiKeyId":row["apiKeyId"],"apiKeyName":row["apiKeyName"],
        "hasPipelineDetails":row["hasPipelineDetails"]==1
    })
}
pub(super) fn list(db: &Connection, q: &QueryMap, limit: u32) -> Result<Value> {
    let mut sql=String::from("SELECT id,timestamp,method,path,status,model,requested_model,provider,account,duration,
    tokens_in,tokens_out,tokens_cache_read,tokens_cache_creation,tokens_reasoning,source_format,target_format,
    error,combo_name,combo_step_id,combo_execution_key,api_key_id,api_key_name,has_pipeline_details,length(request_body)>0 has_request_body,
    length(response_body)>0 has_response_body FROM call_logs WHERE 1");
    let mut values = vec![];
    for (field, columns) in [
        ("model", &["model", "requested_model"][..]),
        ("account", &["account"]),
        ("provider", &["provider"]),
        ("apiKey", &["api_key_name", "api_key_id"]),
        (
            "search",
            &[
                "model",
                "path",
                "account",
                "requested_model",
                "provider",
                "api_key_name",
                "api_key_id",
                "combo_name",
                "combo_step_id",
                "combo_execution_key",
                "CAST(status AS TEXT)",
            ],
        ),
    ] {
        if let Some(value) = q.get(field).filter(|v| !v.is_empty()) {
            values.push(format!("%{value}%"));
            let clause = columns
                .iter()
                .map(|col| format!("{col} LIKE ?{}", values.len()))
                .collect::<Vec<_>>()
                .join(" OR ");
            sql.push_str(&format!(" AND ({clause})"));
        }
    }
    if q.get("combo").is_some_and(|v| !v.is_empty()) {
        sql.push_str(" AND combo_name IS NOT NULL");
    }
    match q.get("status").map(String::as_str) {
        Some("error") => sql.push_str(" AND (status>=400 OR error IS NOT NULL)"),
        Some("ok") => sql.push_str(" AND status BETWEEN 200 AND 299"),
        Some(code) if code.parse::<u16>().is_ok() => {
            sql.push_str(" AND status=?");
            values.push(code.into());
        }
        _ => {}
    }
    sql.push_str(&format!(" ORDER BY timestamp DESC LIMIT {limit}"));
    let logs = rows(db, &sql, rusqlite::params_from_iter(values))?;
    Ok(Value::Array(
        logs.iter()
            .map(|row| {
                let mut item = view(row);
                item["hasRequestBody"] = json!(row["hasRequestBody"] == 1);
                item["hasResponseBody"] = json!(row["hasResponseBody"] == 1);
                item
            })
            .collect(),
    ))
}

fn payload(raw: &Value) -> Value {
    let Some(text) = raw.as_str().filter(|s| !s.trim().is_empty()) else {
        return Value::Null;
    };
    serde_json::from_str(text).unwrap_or_else(|_| json!({"_rawText":text}))
}

pub(super) fn detail(db: &Connection, id: &str) -> Result<Response> {
    let Some(row) = rows(db, "SELECT * FROM call_logs WHERE id=?", [id])?.pop() else {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({"error":"Log not found"})),
        )
            .into_response());
    };
    Ok(Json(load_detail(db, &row, id)?).into_response())
}
pub(crate) fn load_detail(db: &Connection, row: &Value, id: &str) -> Result<Value> {
    let mut item = view(row);
    item["connectionId"] = row["connectionId"].clone();
    item["artifactRelPath"] = row["artifactRelpath"].clone();
    item["requestBody"] = payload(&row["requestBody"]);
    item["responseBody"] = payload(&row["responseBody"]);
    if let Some(d)=rows(db,"SELECT client_request,translated_request,provider_response,client_response FROM request_detail_logs WHERE call_log_id=? ORDER BY timestamp DESC LIMIT 1",[id])?.pop(){
        item["hasPipelineDetails"]=json!(true);
        item["pipelinePayloads"]=json!({"clientRequest":payload(&d["clientRequest"]),"providerRequest":payload(&d["translatedRequest"]),"providerResponse":payload(&d["providerResponse"]),"clientResponse":payload(&d["clientResponse"])});
    }
    Ok(item)
}
#[test]
fn filters_and_detail() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(include_str!("../../schema/001_initial_schema.sql"))?;
    db.execute_batch(include_str!("../../schema/006_detailed_request_logs.sql"))?;
    db.execute_batch(include_str!("../../schema/009_requested_model.sql"))?;
    db.execute_batch(include_str!(
        "../../schema/018_call_logs_detailed_tokens.sql"
    ))?;
    crate::bootstrap::ensure_call_columns(&db)?;
    db.execute_batch("INSERT INTO call_logs(id,timestamp,status,requested_model,api_key_id,tokens_cache_read,tokens_cache_creation,tokens_reasoning,request_body,error) VALUES('a','now',200,'alias','key-id',7,2,3,'{}','error')")?;
    let filters = QueryMap::from([
        ("search".into(), "200".into()),
        ("model".into(), "lia".into()),
        ("apiKey".into(), "ey-i".into()),
        ("status".into(), "error".into()),
    ]);
    let entry = &list(&db, &filters, 10)?[0];
    assert_eq!(
        entry["tokens"],
        json!({"in":0,"out":0,"cacheRead":7,"cacheWrite":2,"reasoning":3})
    );
    assert_eq!(entry["hasRequestBody"], true);
    assert!(entry.get("requestBody").is_none());
    assert_eq!(detail(&db, "a")?.status(), 200);
    assert_eq!(detail(&db, "b")?.status(), 404);
    assert_eq!(payload(&json!("text")), json!({"_rawText":"text"}));
    Ok(())
}
