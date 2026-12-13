use super::*;
use axum::{
    body::Bytes,
    extract::Path,
    http::{HeaderMap, Uri, header},
};
use chrono::{SecondsFormat, Utc};
use rusqlite::{TransactionBehavior, types::Value as Sql};
use std::{collections::HashSet, sync::LazyLock};
use uuid::Uuid;

mod access;
mod capture;
mod references;
mod validate;
mod write;
pub(super) static SPEC: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/key-templates.json")).unwrap()
});

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/keys/{id}/access", axum::routing::post(access::assign))
        .route("/api/key-templates", get(handle).post(handle))
        .route(
            "/api/key-templates/{id}",
            get(handle).patch(handle).delete(handle),
        )
        .route("/api/keys/{id}/template-policy", get(handle))
}

// The same upgrade is used at startup and after restoring an older SQLite snapshot.
pub(crate) fn columns(db: &Connection) -> Result<()> {
    let existing = db
        .prepare("SELECT name FROM pragma_table_info('api_keys')")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    for field in SPEC["fields"].as_array().unwrap() {
        let name = field["column"].as_str().unwrap();
        if existing.contains(name) {
            continue;
        }
        let kind = match field["kind"].as_str().unwrap() {
            "boolFalse" | "int0" => "INTEGER NOT NULL DEFAULT 0",
            "boolTrue" => "INTEGER NOT NULL DEFAULT 1",
            "list" => "TEXT NOT NULL DEFAULT '[]'",
            "combos" => r#"TEXT DEFAULT '["combo/*"]'"#,
            "nullablePositive" => "REAL",
            "nullableInt" => "INTEGER",
            "modelAccessMode" => "TEXT DEFAULT 'all'",
            _ => "TEXT",
        };
        db.execute_batch(&format!("ALTER TABLE api_keys ADD COLUMN {name} {kind}"))?;
    }
    for name in ["expires_at", "revoked_at"] {
        if !existing.contains(name) {
            db.execute_batch(&format!("ALTER TABLE api_keys ADD COLUMN {name} TEXT"))?;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Failure(u16, Value);
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key template error {}", self.0)
    }
}
impl std::error::Error for Failure {}
fn fail(status: u16, code: &str, message: &str) -> anyhow::Error {
    Failure(status, json!({"code":code,"error":message})).into()
}
fn missing() -> anyhow::Error {
    fail(404, "TEMPLATE_NOT_FOUND", "Template not found")
}
fn respond(status: u16, body: Value) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        [(header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}
fn failure(err: anyhow::Error) -> Response {
    match err.downcast::<Failure>() {
        Ok(Failure(status, body)) => respond(status, body),
        Err(e) => {
            eprintln!("Key template transaction failed: {e}");
            respond(
                500,
                json!({"code":"INTERNAL_ERROR","error":"Key template operation failed"}),
            )
        }
    }
}
fn permission(policy: &Value, authenticated: bool) -> Result<()> {
    if !authenticated
        && policy["key"]["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|s| s == "manage" || s == "admin"))
    {
        return Err(Failure(401,json!({"error":{"message":"Authentication required","type":"invalid_request","code":"unauthorized"}})).into());
    }
    Ok(())
}
fn validate_body(kind: &str, input: &Value) -> Result<Value> {
    validate::parse(kind, input).map_err(|issues| {
        Failure(
            400,
            json!({"code":"VALIDATION_FAILED","error":"Invalid request","issues":issues}),
        )
        .into()
    })
}
fn stored(mut row: Value) -> Result<Value> {
    let policy = serde_json::from_str::<Value>(row["policy"].as_str().unwrap_or_default())
        .map_err(|_| {
            fail(
                422,
                "VALIDATION_FAILED",
                "Stored template policy is unreadable",
            )
        })?;
    if row["schemaVersion"] != 1 {
        return Err(fail(
            422,
            "VALIDATION_FAILED",
            "Unsupported stored template version",
        ));
    }
    if let Err(issues) = validate::parse("policy", &policy) {
        return Err(Failure(422,json!({"code":"VALIDATION_FAILED","error":"Stored template policy is invalid","issues":issues})).into());
    }
    row["policy"] = policy;
    Ok(row)
}
fn find(db: &Connection, id: &str) -> Result<Value> {
    native::rows(db, "SELECT * FROM key_templates WHERE id=?", [id])?
        .pop()
        .ok_or_else(missing)
}
fn audit(db: &Connection, action: &str, id: &str, data: Value) -> Result<()> {
    db.execute(
        "INSERT INTO audit_log(action,target,resource_type,details) VALUES(?,?,?,?)",
        params![
            action,
            id,
            if action.starts_with("keyTemplate.") {
                "key_template"
            } else {
                "api_key"
            },
            data.to_string()
        ],
    )?;
    Ok(())
}
fn execute(
    db: &Connection,
    method: &Method,
    id: Option<&str>,
    preview: bool,
    body: Value,
    auth: bool,
) -> Result<Value> {
    if preview {
        return capture::preview(db, id.unwrap());
    }
    if method == Method::GET {
        if let Some(id) = id {
            let template = stored(find(db, id)?)?;
            return Ok(
                json!({"template":template,"referenceIssues":references::check(db,&template["policy"])?}),
            );
        }
        let mut templates = vec![];
        let mut unreadable = vec![];
        for row in native::rows(
            db,
            "SELECT * FROM key_templates ORDER BY name COLLATE NOCASE,id",
            [],
        )? {
            let short = json!({"id":row["id"],"name":row["name"],"revision":row["revision"],"code":"VALIDATION_FAILED"});
            match stored(row) {
                Ok(v) => templates.push(v),
                Err(_) => unreadable.push(short),
            }
        }
        return Ok(json!({"templates":templates,"unreadable":unreadable}));
    }
    if method == Method::DELETE {
        let id = id.unwrap();
        if db.execute("DELETE FROM key_templates WHERE id=?", [id])? == 0 {
            return Err(missing());
        }
        audit(db, "keyTemplate.delete", id, json!({}))?;
        return Ok(json!({"success":true}));
    }
    let creating = method == Method::POST;
    let mut data = validate_body(if creating { "create" } else { "update" }, &body)?;
    let mut warnings = json!([]);
    if let Some(key) = data["fromKeyId"].as_str() {
        let snapshot = capture::preview(db, key)?;
        data["policy"] = snapshot["policy"].clone();
        warnings = snapshot["warnings"].clone();
    }
    permission(&data["policy"], auth)?;
    let pending: Vec<_> = warnings
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| {
            w["requiresAcknowledgement"] == true
                && !data["acknowledge"]
                    .as_array()
                    .is_some_and(|a| a.contains(&w["code"]))
        })
        .collect();
    if !pending.is_empty() {
        let codes = pending
            .iter()
            .filter_map(|w| w["code"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Failure(409,json!({"code":"ACKNOWLEDGEMENT_REQUIRED","error":format!("Acknowledge before saving: {codes}"),"warnings":pending})).into());
    }
    let current = if let Some(id) = id {
        let c = find(db, id)?;
        if c["revision"] != data["revision"] {
            return Err(fail(
                409,
                "REVISION_CONFLICT",
                &format!(
                    "The template changed (current revision {}); reload and reapply your edits",
                    c["revision"]
                ),
            ));
        }
        c
    } else {
        Value::Null
    };
    let id = id
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let name = data["name"]
        .as_str()
        .or_else(|| current["name"].as_str())
        .unwrap();
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM key_templates WHERE name=? COLLATE NOCASE AND id<>?)",
        params![name, id],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(fail(
            409,
            "TEMPLATE_NAME_CONFLICT",
            &format!("A template named \"{name}\" already exists"),
        ));
    }
    let desc = data["description"]
        .as_str()
        .or_else(|| current["description"].as_str())
        .unwrap_or("");
    let policy = data
        .get("policy")
        .map(Value::to_string)
        .unwrap_or_else(|| current["policy"].as_str().unwrap().to_owned());
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if creating {
        db.execute("INSERT INTO key_templates(id,name,description,policy,created_at,updated_at) VALUES(?,?,?,?,?,?)",params![id,name,desc,policy,now,now])?;
        audit(
            db,
            "keyTemplate.create",
            &id,
            json!({"name":name,"source":if data.get("fromKeyId").is_some(){"key"}else{"policy"}}),
        )?;
    } else {
        db.execute("UPDATE key_templates SET name=?,description=?,policy=?,schema_version=1,revision=revision+1,updated_at=? WHERE id=? AND revision=?",params![name,desc,policy,now,id,data["revision"].as_i64()])?;
        let fields: Vec<_> = ["name", "description", "policy"]
            .into_iter()
            .filter(|s| data.get(s).is_some())
            .collect();
        audit(
            db,
            "keyTemplate.update",
            &id,
            json!({"revision":current["revision"].as_u64().unwrap()+1,"fields":fields}),
        )?;
    }
    let template = stored(find(db, &id)?)?;
    Ok(if creating {
        json!({"template":template,"warnings":warnings})
    } else {
        json!({"template":template})
    })
}

async fn transaction(
    app: App,
    method: Method,
    op: impl FnOnce(&Connection) -> Result<Value> + Send + 'static,
) -> Response {
    let dir = app.server.as_ref().unwrap().data.clone();
    app.store
        .run(move |db| {
            let write = method != Method::GET;
            let tx = rusqlite::Transaction::new_unchecked(
                db,
                if write {
                    TransactionBehavior::Immediate
                } else {
                    TransactionBehavior::Deferred
                },
            )?;
            let result = op(&tx)?;
            tx.commit()?;
            if write && let Err(e) = database::pre_write(db, &dir) {
                eprintln!("Key template backup failed: {e}");
            }
            Ok(respond(
                if method == Method::POST { 201 } else { 200 },
                result,
            ))
        })
        .await
        .unwrap_or_else(failure)
}
async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(mut path): Path<HashMap<String, String>>,
    raw: Bytes,
) -> Response {
    let auth = auth::valid(&app, &headers);
    let body = if matches!(method, Method::POST | Method::PATCH) {
        match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(_) => return failure(fail(400, "INVALID_JSON", "Invalid JSON body")),
        }
    } else {
        Value::Null
    };
    let preview = uri.path().starts_with("/api/keys/");
    transaction(app, method.clone(), move |db| {
        execute(
            db,
            &method,
            path.remove("id").as_deref(),
            preview,
            body,
            auth,
        )
    })
    .await
}
pub(super) async fn issue(app: App, headers: HeaderMap, body: Value) -> Response {
    let auth = auth::valid(&app, &headers);
    let state = app.clone();
    transaction(app, Method::POST, move |db| {
        write::issue(db, &state, auth, body)
    })
    .await
}
