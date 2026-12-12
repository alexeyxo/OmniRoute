use super::*;
use axum::{
    body::Bytes,
    extract::{OriginalUri, Query},
    http::Method,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashMap;

pub(super) const ROOT: &str = "/api/playground/presets";
pub(super) fn matches(path: &str) -> bool {
    path == ROOT || path.starts_with("/api/playground/presets/")
}
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(ROOT, get(handler).post(handler).options(handler))
        .route(
            "/api/playground/presets/{id}",
            get(handler).put(handler).delete(handler).options(handler),
        )
}

fn cors(detail: bool) -> [(&'static str, &'static str); 2] {
    [
        (
            "access-control-allow-methods",
            if detail {
                "GET, PUT, DELETE, OPTIONS"
            } else {
                "GET, POST, OPTIONS"
            },
        ),
        ("access-control-allow-headers", "*"),
    ]
}

fn failure(code: StatusCode, message: &str) -> Response {
    let kind = match code {
        StatusCode::NOT_FOUND => "model_not_found",
        StatusCode::UNAUTHORIZED => "invalid_api_key",
        _ => "bad_request",
    };
    (code,Json(json!({"error":{"message":message,"type":if code==StatusCode::UNAUTHORIZED{"authentication_error"}else{"invalid_request_error"},"code":kind}}))).into_response()
}
pub(super) fn denied(path: &str, message: &str) -> Response {
    (
        cors(path != ROOT),
        failure(StatusCode::UNAUTHORIZED, message),
    )
        .into_response()
}

fn row(r: &Row<'_>) -> rusqlite::Result<Value> {
    let fields = r.get::<_, String>("params_json")?;
    let settings = serde_json::from_str::<Value>(&fields)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    Ok(
        json!({"id":r.get::<_,String>("id")?,"name":r.get::<_,String>("name")?,
        "endpoint":r.get::<_,String>("endpoint")?,"model":r.get::<_,String>("model")?,
        "system":r.get::<_,Option<String>>("system")?,"params":settings,
        "created_at":r.get::<_,String>("created_at")?}),
    )
}
fn list(db: &Connection, q: &HashMap<String, String>) -> Result<Response> {
    let mut errors = Vec::new();
    let mut page = |key: &str| {
        let s = q.get(key).filter(|s| !s.is_empty())?.trim();
        let n = if s.is_empty() {
            0.0
        } else {
            s.parse::<f64>().unwrap_or(f64::NAN)
        };
        let error = if !n.is_finite() {
            "Invalid input: expected number, received NaN"
        } else if n.fract() != 0.0 {
            "Invalid input: expected int, received number"
        } else if n < 0.0 {
            "Too small: expected number to be >=0"
        } else if key == "limit" && n > 200.0 {
            "Too big: expected number to be <=200"
        } else if n > 9007199254740991.0 {
            "Too big: expected int to be <=9007199254740991"
        } else {
            return Some(n as i64);
        };
        errors.push(json!({"field":key,"message":error}));
        None
    };
    let offset = page("offset").unwrap_or(0);
    let limit = page("limit");
    if !errors.is_empty() {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({"message":"Invalid request","details":errors})),
        )
            .into_response());
    }
    let mut stmt =
        db.prepare("SELECT * FROM playground_presets ORDER BY created_at DESC LIMIT ? OFFSET ?")?;
    let rows = stmt
        .query_map(
            [
                limit.unwrap_or(-1),
                if limit.is_some() { offset } else { 0 },
            ],
            row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let total: i64 = db.query_row("SELECT count(*) FROM playground_presets", [], |r| r.get(0))?;
    Ok(Json(json!({"presets":rows,"total":total})).into_response())
}
fn wrong(field: &str, expected: &str, v: Option<&Value>) -> String {
    let received = match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::String(_)) => "string",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Array(_)) => "array",
        Some(Value::Number(_)) => "number",
        Some(Value::Object(_)) => "object",
    };
    format!("{field}: Invalid input: expected {expected}, received {received}")
}
fn validate(v: &Value, create: bool) -> Option<String> {
    if !v.is_object() {
        return Some(wrong("body", "object", Some(v)));
    }
    for field in ["name", "endpoint", "model", "system"] {
        let input = v.get(field);
        if input.is_none() && (!create || field == "system")
            || field == "system" && v[field].is_null()
        {
            continue;
        }
        let Some(s) = v[field].as_str() else {
            return Some(wrong(field, "string", input));
        };
        if s.is_empty() && field != "system" {
            return Some(format!(
                "{field}: Too small: expected string to have >=1 characters"
            ));
        }
        let max = match field {
            "name" => 100,
            "system" => 50000,
            _ => continue,
        };
        if s.encode_utf16().count() > max {
            return Some(format!(
                "{field}: Too big: expected string to have <={max} characters"
            ));
        }
    }
    v.get("params")
        .filter(|p| !p.is_object())
        .map(|p| wrong("params", "record", Some(p)))
}

fn valid_uuid(id: &str) -> bool {
    let Ok(uuid) = uuid::Uuid::parse_str(id) else {
        return false;
    };
    id.len() == 36
        && (uuid.is_nil()
            || uuid.is_max()
            || (uuid.get_variant() == uuid::Variant::RFC4122
                && (1..=8).contains(&uuid.get_version_num())))
}
fn persist(db: &Connection, id: &str, method: Method, body: &[u8]) -> Result<Response> {
    let create = method == Method::POST;
    if !create && !valid_uuid(id) {
        return Ok(failure(
            StatusCode::BAD_REQUEST,
            "Invalid preset id: must be a valid UUID",
        ));
    }
    let mut value = json!({"system":null,"params":{}});
    if create || method == Method::PUT {
        let Ok(input) = serde_json::from_slice::<Value>(body) else {
            return Ok(failure(StatusCode::BAD_REQUEST, "Invalid JSON body"));
        };
        if let Some(issue) = validate(&input, create) {
            return Ok(failure(StatusCode::BAD_REQUEST, &issue));
        }
        value = input;
    }
    let id = if create {
        uuid::Uuid::new_v4().to_string()
    } else {
        id.to_owned()
    };
    let tx = db.unchecked_transaction()?;
    let fetch = || {
        tx.query_row("SELECT * FROM playground_presets WHERE id=?", [&id], row)
            .optional()
    };
    if !create {
        let Some(current) = fetch()? else {
            return Ok(failure(
                StatusCode::NOT_FOUND,
                &format!("Preset not found: {id}"),
            ));
        };
        if method == Method::GET {
            return Ok(Json(current).into_response());
        }
        if method == Method::DELETE {
            tx.execute("DELETE FROM playground_presets WHERE id=?", [&id])?;
            tx.commit()?;
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        for key in ["name", "endpoint", "model", "system", "params"] {
            if value.get(key).is_none() {
                value[key] = current[key].clone();
            }
        }
    }
    let settings = value
        .get("params")
        .cloned()
        .unwrap_or_else(|| json!({}))
        .to_string();
    let sql = if create {
        "INSERT INTO playground_presets(name,endpoint,model,system,params_json,id) VALUES(?,?,?,?,?,?)"
    } else {
        "UPDATE playground_presets SET name=?,endpoint=?,model=?,system=?,params_json=? WHERE id=?"
    };
    tx.execute(
        sql,
        params![
            value["name"].as_str(),
            value["endpoint"].as_str(),
            value["model"].as_str(),
            value["system"].as_str(),
            settings,
            id
        ],
    )?;
    let saved = fetch()?.ok_or_else(|| anyhow::anyhow!("Preset missing after save"))?;
    tx.commit()?;
    Ok((
        if create {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(saved),
    )
        .into_response())
}
async fn handler(
    State(app): State<App>,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    body: Bytes,
) -> Response {
    let detail = uri.path() != ROOT;
    if method == Method::OPTIONS {
        return (cors(detail), ()).into_response();
    }
    let result = app
        .store
        .run(move |db| {
            if !detail && method == Method::GET {
                return list(db, &query);
            }
            let id = uri.path().rsplit('/').next().unwrap_or_default();
            persist(db, id, method, &body)
        })
        .await
        .unwrap_or_else(internal);
    (cors(detail), result).into_response()
}
