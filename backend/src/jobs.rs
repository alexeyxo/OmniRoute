// Files and batches use the same owner identity for metadata, content and cursors.
// The native guard sets Owner only after API-key or dashboard authentication.
use super::*;
use axum::{
    Extension,
    extract::{Path, Query},
    http::Method,
};
use native::CORS;
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashMap;

mod batches;
pub(crate) use batches::delete as delete_batch;
mod dashboard;
mod files;
mod validate;
mod worker;
pub(super) use worker::start;
const MAX_BYTES: usize = 512 * 1024 * 1024;
const FILE_TTL: i64 = 30 * 86400;
type Params = HashMap<String, String>;
#[derive(Clone)]
pub(super) struct Owner(pub Option<String>);

pub(super) fn matches(path: &str) -> bool {
    let suffix = path
        .strip_prefix("/api/v1/")
        .or_else(|| path.strip_prefix("/v1/"))
        .or_else(|| path.strip_prefix("/api/"));
    suffix.is_some_and(|p| matches!(p.split('/').next(), Some("files" | "batches")))
}
pub(super) fn routes() -> Router<App> {
    let routes = Router::new()
        .route(
            "/batches",
            get(batches::list).post(batches::create).options(options),
        )
        .route(
            "/batches/delete-completed",
            axum::routing::delete(batches::sweep).options(options),
        )
        .route(
            "/batches/{id}",
            get(batches::item).delete(batches::item).options(options),
        )
        .route("/batches/{id}/cancel", post(batches::item).options(options))
        .route(
            "/files",
            get(files::list)
                .post(files::upload)
                .options(options)
                .layer(DefaultBodyLimit::max(MAX_BYTES + 1024 * 1024)),
        )
        .route(
            "/files/{id}",
            get(files::metadata)
                .delete(files::metadata)
                .options(options),
        )
        .route("/files/{id}/content", get(files::content).options(options));
    Router::new()
        .route("/api/files", get(dashboard::list))
        .route("/api/files/{id}/content", get(files::content))
        .route("/api/batches", get(dashboard::list))
        .route("/api/batches/{id}", get(dashboard::batch))
        .nest("/api/v1", routes.clone())
        .nest("/v1", routes)
}
async fn options() -> Response {
    (StatusCode::NO_CONTENT, CORS).into_response()
}
pub(super) fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED,CORS,Json(json!({"error":{"message":"Authentication required","type":"authentication_error","code":"invalid_api_key"}}))).into_response()
}
fn invalid(status: StatusCode, message: &str) -> Response {
    (
        status,
        CORS,
        Json(json!({"error":{"message":message,"type":"invalid_request_error"}})),
    )
        .into_response()
}
fn bad(message: &str) -> Response {
    invalid(StatusCode::BAD_REQUEST, message)
}
fn missing(message: &str) -> Response {
    invalid(StatusCode::NOT_FOUND, message)
}
fn ok(body: Value) -> Response {
    (CORS, Json(body)).into_response()
}
fn make_id(prefix: &str) -> String {
    format!("{prefix}{:.24}", uuid::Uuid::new_v4().simple().to_string())
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Clone, Copy)]
enum Collection {
    Files,
    Batches,
}
impl Collection {
    fn limit(self, raw: Option<&String>) -> std::result::Result<i64, &'static str> {
        let Some(raw) = raw else {
            return Ok(20);
        };
        match self {
            Self::Files => {
                if raw.is_empty() || !raw.bytes().all(|c| c.is_ascii_digit()) {
                    return Err("limit must be a positive integer");
                }
                raw.parse()
                    .ok()
                    .filter(|v| (1..=10000).contains(v))
                    .ok_or("limit must be between 1 and 10000")
            }
            Self::Batches if raw.is_empty() => Ok(20),
            Self::Batches => raw
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.fract() == 0. && (1.0..=100.0).contains(n))
                .map(|n| n as i64)
                .ok_or("'limit' must be an integer between 1 and 100"),
        }
    }
    fn list(self, db: &Connection, owner: &Owner, q: &Params) -> Result<Response> {
        let limit = match self.limit(q.get("limit")) {
            Ok(n) => n,
            Err(msg) => return Ok(bad(msg)),
        };
        let (table, columns, format, visible) = match self {
            Self::Files => (
                "files",
                files::FIELDS,
                files::format as fn(&Row) -> rusqlite::Result<Value>,
                "deleted_at IS NULL",
            ),
            Self::Batches => (
                "batches",
                "*",
                batches::format as fn(&Row) -> rusqlite::Result<Value>,
                "1",
            ),
        };
        let asc = matches!(self, Self::Files) && q.get("order").is_some_and(|s| s == "asc");
        let (op, dir) = if asc { (">", "ASC") } else { ("<", "DESC") };
        let scope = format!("FROM {table} WHERE {visible} AND (?1 IS NULL OR api_key_id=?1)");
        let cursor = if let Some(id) = q.get("after") {
            db.query_row(
                &format!("SELECT created_at {scope} AND id=?2"),
                params![owner.0, id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        } else {
            None
        };
        let (purpose, filter) = match self {
            Self::Files => (
                q.get("purpose").filter(|s| !s.is_empty()),
                "(?2 IS NULL OR purpose=?2)",
            ),
            Self::Batches => (None, "?2 IS NULL"),
        };
        let total: i64 = db.query_row(
            &format!("SELECT COUNT(*) {scope} AND {filter}"),
            params![owner.0, purpose],
            |r| r.get(0),
        )?;
        let sql = format!(
            "SELECT {columns} {scope} AND {filter} AND (?3 IS NULL OR (created_at,id) {op} (?3,?4)) ORDER BY created_at {dir},id {dir} LIMIT ?5"
        );
        let mut stmt = db.prepare(&sql)?;
        let mut data = stmt
            .query_map(
                params![owner.0, purpose, cursor, q.get("after"), limit + 1],
                format,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = data.len() > limit as usize;
        data.truncate(limit as usize);
        Ok(ok(
            json!({"object":"list","first_id":data.first().map(|v|&v["id"]),"last_id":data.last().map(|v|&v["id"]),"data":data,"total_count":total,"has_more":more}),
        ))
    }
}
