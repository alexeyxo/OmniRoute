use super::*;
use axum::{extract::Query, http::Method};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use native::rows;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/registered-keys", get(handle).post(handle))
        .route("/api/v1/registered-keys/{id}", get(handle).delete(handle))
        .route("/api/v1/registered-keys/{id}/revoke", post(handle))
        .route("/api/v1/accounts/{id}/limits", get(handle).put(handle))
        .route(
            "/api/v1/providers/{provider}/limits",
            get(handle).put(handle),
        )
        .route("/api/v1/quotas/check", get(handle))
}
pub fn management(path: &str) -> bool {
    path.starts_with("/api/v1/registered-keys")
        || path.starts_with("/api/v1/accounts/")
        || path == "/api/v1/quotas/check"
        || (path.starts_with("/api/v1/providers/") && path.ends_with("/limits"))
}
const SELECT: &str = "SELECT id,key_prefix,name,provider,account_id,is_active,revoked_at,expires_at,daily_budget,hourly_budget,daily_used,hourly_used,last_reset_day,last_reset_hour,created_at,updated_at FROM registered_keys";
fn hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}
fn limits(db: &Connection, table: &str, col: &str, id: &str) -> Result<Option<Value>> {
    db.execute(&format!("UPDATE {table} SET daily_issued=CASE WHEN last_reset_day=date('now') THEN daily_issued ELSE 0 END,hourly_issued=CASE WHEN last_reset_hour=strftime('%Y-%m-%dT%H','now') THEN hourly_issued ELSE 0 END,last_reset_day=date('now'),last_reset_hour=strftime('%Y-%m-%dT%H','now') WHERE {col}=?"),[id])?;
    Ok(rows(db, &format!("SELECT * FROM {table} WHERE {col}=?"), [id])?.pop())
}
fn quota(db: &Connection, provider: &str, account: &str, issue: bool) -> Result<Option<String>> {
    for (table, col, id) in [
        ("provider_key_limits", "provider", provider),
        ("account_key_limits", "account_id", account),
    ] {
        if id.is_empty() {
            continue;
        }
        let Some(l) = limits(db, table, col, id)? else {
            continue;
        };
        let active:u64=db.query_row(&format!("SELECT count(*) FROM registered_keys WHERE {col}=? AND is_active=1 AND (expires_at IS NULL OR unixepoch(expires_at)>unixepoch())"),[id],|r|r.get(0))?;
        for (name, n) in [
            ("maxActiveKeys", active),
            ("dailyIssueLimit", l["dailyIssued"].as_u64().unwrap_or(0)),
            ("hourlyIssueLimit", l["hourlyIssued"].as_u64().unwrap_or(0)),
        ] {
            if l[name].as_u64().is_some_and(|max| n >= max) {
                return Ok(Some(format!("{col} {name} exceeded")));
            }
        }
        if issue {
            db.execute(&format!("UPDATE {table} SET daily_issued=daily_issued+1,hourly_issued=hourly_issued+1,updated_at=datetime('now') WHERE {col}=?"),[id])?;
        }
    }
    Ok(None)
}
pub fn authorize(
    db: &Connection,
    key: &str,
    count: bool,
    stored_owner: bool,
) -> Result<std::result::Result<keys::Policy, StatusCode>> {
    let (column, key) = if stored_owner {
        ("id", key.to_owned())
    } else {
        ("key", hash(key))
    };
    let Some(row)=rows(db,&format!("{SELECT} WHERE {column}=? AND is_active=1 AND (expires_at IS NULL OR unixepoch(expires_at)>unixepoch())"),[key])?.pop()else{return Ok(Err(StatusCode::UNAUTHORIZED))};
    let id = row["id"].as_str().unwrap();
    if count {
        let n=db.execute("UPDATE registered_keys SET daily_used=CASE WHEN last_reset_day=date('now') THEN daily_used+1 ELSE 1 END,hourly_used=CASE WHEN last_reset_hour=strftime('%Y-%m-%dT%H','now') THEN hourly_used+1 ELSE 1 END,last_reset_day=date('now'),last_reset_hour=strftime('%Y-%m-%dT%H','now'),updated_at=datetime('now') WHERE id=? AND (daily_budget IS NULL OR last_reset_day<>date('now') OR daily_used<daily_budget) AND (hourly_budget IS NULL OR last_reset_hour<>strftime('%Y-%m-%dT%H','now') OR hourly_used<hourly_budget)",[id])?;
        if n == 0 {
            return Ok(Err(StatusCode::TOO_MANY_REQUESTS));
        }
    }
    Ok(Ok(keys::Policy {
        exclusive: false,
        restrictions: Default::default(),
        token_limits: crate::quota::tokens::enabled(db, id)?,
        groups: None,
        quotas: Default::default(),
        budget_denial: None,
        billing_team: None,
        id: id.into(),
        name: row["name"].as_str().unwrap_or_default().into(),
        models: vec![],
        connections: vec![],
        provider: row["provider"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from),
        no_log: false,
    }))
}
async fn handle(
    State(app): State<App>,
    uri: axum::http::Uri,
    method: Method,
    Query(q): Query<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    let data: Value = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return bad("Invalid JSON"),
        }
    };
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let tx =
            rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
        let path = uri.path();
        let provider = q
            .get("provider")
            .map(String::as_str)
            .or_else(|| data["provider"].as_str())
            .unwrap_or_default();
        let account = q
            .get("accountId")
            .map(String::as_str)
            .or_else(|| data["accountId"].as_str())
            .unwrap_or_default();
        let id = path.split('/').nth(4).unwrap_or_default();
        let mut status = StatusCode::OK;
        let result = if path.ends_with("/limits") {
            let (table, col, field) = if path.contains("/accounts/") {
                ("account_key_limits", "account_id", "accountId")
            } else {
                ("provider_key_limits", "provider", "provider")
            };
            if method == Method::PUT {
                tx.execute(
                    &format!("INSERT OR IGNORE INTO {table}({col}) VALUES(?)"),
                    [id],
                )?;
                for (key, column) in [
                    ("maxActiveKeys", "max_active_keys"),
                    ("dailyIssueLimit", "daily_issue_limit"),
                    ("hourlyIssueLimit", "hourly_issue_limit"),
                ] {
                    if let Some(v) = data.get(key) {
                        if !v.is_null() && !v.as_i64().is_some_and(|n| n > 0) {
                            return Ok(bad("Expected a positive limit or null"));
                        }
                        tx.execute(&format!("UPDATE {table} SET {column}=?,updated_at=datetime('now') WHERE {col}=?"),params![v.as_i64(),id])?;
                    }
                }
            }
            json!({(field):id,"limits":limits(&tx,table,col,id)?})
        } else if path.ends_with("/quotas/check") {
            let reason = quota(&tx, provider, account, false)?;
            let mut result = json!({"allowed":reason.is_none(),"provider":(!provider.is_empty()).then_some(provider),"accountId":(!account.is_empty()).then_some(account),"checkedAt":chrono::Utc::now()});
            if let Some(message) = reason {
                result["errorCode"] = json!(if message.contains("maxActiveKeys") {
                    "MAX_ACTIVE_KEYS_EXCEEDED"
                } else if message.starts_with("provider ") {
                    "PROVIDER_QUOTA_EXCEEDED"
                } else {
                    "ACCOUNT_QUOTA_EXCEEDED"
                });
                result["reason"] = message.into();
            }
            result
        } else if !id.is_empty() {
            if method == Method::GET {
                let Some(row) = rows(&tx, &format!("{SELECT} WHERE id=?"), [id])?.pop() else {
                    return Ok(admin::missing());
                };
                json!({"key":row})
            } else {
                if tx.execute("UPDATE registered_keys SET is_active=0,revoked_at=datetime('now'),updated_at=datetime('now') WHERE id=? AND is_active=1",[id])?==0{return Ok(admin::missing())}
                json!({"success":true,"id":id,"revokedAt":chrono::Utc::now()})
            }
        } else if method == Method::GET {
            let keys = rows(
                &tx,
                &format!(
                    "{SELECT} WHERE (?1='' OR provider=?1) AND (?2='' OR account_id=?2) ORDER BY created_at DESC LIMIT 500"
                ),
                [provider, account],
            )?;
            json!({"keys":keys,"total":keys.len()})
        } else {
            let Some(name) = data["name"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.len() <= 120)
            else {
                return Ok(bad("Invalid key name"));
            };
            for f in ["dailyBudget", "hourlyBudget"] {
                if !data[f].is_null() && !data[f].as_i64().is_some_and(|v| v > 0) {
                    return Ok(bad("Invalid budget"));
                }
            }
            let expiry = data["expiresAt"].as_str();
            if expiry.is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_err()) {
                return Ok(bad("Invalid expiry"));
            }
            let idem = data["idempotencyKey"].as_str();
            if idem.is_some()
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM registered_keys WHERE idempotency_key=?)",
                    [idem],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Ok(error(StatusCode::CONFLICT, "Idempotency key already used"));
            }
            if let Some(reason) = quota(&tx, provider, account, true)? {
                return Ok(error(StatusCode::TOO_MANY_REQUESTS, reason));
            }
            let key = format!("ork_{}", URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>()));
            let id = uuid::Uuid::new_v4().to_string();
            let now = chrono::Utc::now().to_rfc3339();
            tx.execute("INSERT INTO registered_keys(id,key,key_prefix,name,provider,account_id,idempotency_key,expires_at,daily_budget,hourly_budget,created_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)",params![id,hash(&key),&key[..12],name,provider,account,idem,expiry,data["dailyBudget"].as_i64(),data["hourlyBudget"].as_i64(),now])?;
            status = StatusCode::CREATED;
            json!({"key":key,"keyId":id,"keyPrefix":&key[..12],"provider":provider,"accountId":account,"name":name,"expiresAt":expiry,"createdAt":now,"warning":"Store this key securely — it will not be shown again."})
        };
        tx.commit()?;
        Ok((status, Json(result)).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}
