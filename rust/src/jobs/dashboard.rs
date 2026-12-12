// Management responses contain the stored camelCase fields, distinct from v1.
use super::*;
use axum::extract::OriginalUri;

fn record(row: &Row) -> rusqlite::Result<Value> {
    let mut v = admin::row_value(row, false)?;
    for (index, column) in row.as_ref().column_names().iter().enumerate() {
        if row.get_ref(index)?.data_type() == rusqlite::types::Type::Null {
            v[backup::camel(column)] = Value::Null;
        }
    }
    for field in ["usage", "errors"] {
        if let Some(raw) = v[field].as_str() {
            v[field] = serde_json::from_str(raw).unwrap_or_default();
        }
    }
    Ok(v)
}
pub(super) async fn list(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<Params>,
) -> Response {
    let limit=match q.get("limit").filter(|s|!s.is_empty()){
        None=>100,
        Some(raw)=>match raw.parse::<i64>(){
            Ok(n) if !raw.starts_with('+') && n.unsigned_abs()<=9_007_199_254_740_991=>n,
            _=>return (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"limit must be an integer","type":"invalid_request_error"}}))).into_response()
        }
    };
    let (key, sql) = if uri.path() == "/api/files" {
        (
            "files",
            "SELECT id,bytes,created_at,filename,purpose,mime_type,api_key_id,expires_at,deleted_at FROM files WHERE deleted_at IS NULL AND (?1 IS NULL OR api_key_id=?1) ORDER BY created_at DESC,id DESC LIMIT ?2",
        )
    } else {
        (
            "batches",
            "SELECT * FROM batches WHERE (?1 IS NULL OR api_key_id=?1) ORDER BY created_at DESC,id DESC LIMIT ?2",
        )
    };
    app.store
        .run(move |db| {
            let mut stmt = db.prepare(sql)?;
            let records = stmt
                .query_map(params![owner.0, limit], record)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Json(json!({(key):records})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
pub(super) async fn batch(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    Path(id): Path<String>,
) -> Response {
    app.store
        .run(move |db| {
            let found = db
                .query_row(
                    "SELECT * FROM batches WHERE id=?1 AND (?2 IS NULL OR api_key_id=?2)",
                    params![id, owner.0],
                    record,
                )
                .optional()?;
            Ok(match found {
                Some(batch) => Json(json!({"batch":batch})).into_response(),
                None => (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error":"Batch not found"})),
                )
                    .into_response(),
            })
        })
        .await
        .unwrap_or_else(internal)
}
