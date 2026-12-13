use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::distr::{Alphanumeric, SampleString};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(super) fn list(db: &Connection, path: &str, key: Option<&str>) -> Result<Response> {
    if path == "servers" {
        let servers = rows(
            db,
            "SELECT id,name,url,connected_at AS connectedAt,last_sync_at AS lastSyncAt,status,error_message AS errorMessage FROM community_servers",
            [],
        )?;
        return Ok(ok(json!({"servers":servers})));
    }
    let Some(id) = key else {
        return Ok(invalid("apiKeyId required"));
    };
    let invites = rows(
        db,
        "SELECT id,code,server_url AS serverUrl,max_uses AS maxUses,use_count AS useCount,expires_at AS expiresAt,revoked_at AS revokedAt,created_at AS createdAt FROM invite_tokens WHERE created_by=? ORDER BY created_at DESC",
        [id],
    )?;
    Ok(ok(json!({"invites":invites})))
}
pub(super) fn delete(db: &Connection, path: &str, id: Option<&str>) -> Result<Response> {
    let Some(id) = id else {
        return Ok(invalid("id required"));
    };
    let query = if path == "servers" {
        "UPDATE community_servers SET status='disconnected' WHERE id=?"
    } else {
        "UPDATE invite_tokens SET revoked_at=datetime('now') WHERE id=?"
    };
    db.execute(query, [id])?;
    Ok(ok(json!({"success":true})))
}
pub(super) fn invite(db: &Connection, path: &str, v: &Value) -> Result<Response> {
    if path == "invite" {
        if let Some(err) = validate::invalid_fields(v, &["apiKeyId", "serverUrl", "maxUses"]) {
            return Ok(err);
        }
        let code = Alphanumeric.sample_string(&mut rand::rng(), 8);
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let hash = hex::encode(Sha256::digest(token.as_bytes()));
        db.execute("INSERT INTO invite_tokens(id,code,token_hash,created_by,server_url,max_uses) VALUES(?,?,?,?,?,?)",params![Uuid::new_v4().to_string(),code,hash,v["apiKeyId"].as_str(),v["serverUrl"].as_str(),v["maxUses"].as_f64().unwrap_or(1.)])?;
        return Ok((
            StatusCode::CREATED,
            native::CORS,
            Json(json!({"code":code,"token":token})),
        )
            .into_response());
    }
    if let Some(err) = validate::invalid_fields(v, &["code", "apiKeyId"]) {
        return Ok(err);
    }
    let code = v["code"].as_str().unwrap();
    let key = v["apiKeyId"].as_str().unwrap();
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let Some(row)=native::rows(&tx,"SELECT created_by,server_url,max_uses,use_count,revoked_at,datetime(expires_at)<datetime('now') AS expired FROM invite_tokens WHERE code=?",[code])?.pop()else{return Ok(invalid("Invalid invite code"))};
    if !row["revokedAt"].is_null() {
        return Ok(invalid("Invite has been revoked"));
    }
    if row["expired"] == 1 {
        return Ok(invalid("Invite has expired"));
    }
    if row["useCount"].as_i64() >= row["maxUses"].as_i64() {
        return Ok(invalid("Invite has been fully redeemed"));
    }
    if row["createdBy"] == key {
        return Ok(invalid("Cannot redeem your own invite"));
    }
    let changed=tx.execute("UPDATE invite_tokens SET use_count=use_count+1,used_by=? WHERE code=? AND revoked_at IS NULL AND use_count<max_uses AND (expires_at IS NULL OR expires_at>datetime('now'))",params![key,code])?;
    if changed != 1 {
        return Ok(invalid("Failed to redeem invite"));
    }
    tx.commit()?;
    let mut result = json!({"success":true});
    if let Some(url) = row["serverUrl"].as_str().filter(|url| !url.is_empty()) {
        result["serverUrl"] = json!(url)
    }
    Ok(ok(result))
}

// Compatible with the pinned server's stored hashes. Bound CPU work outside both
// the SQLite queue and Tokio's async workers.
async fn server_hash(token: String) -> Result<String> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let slot = SLOTS.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let mut hash = [0; 32];
        ring::pbkdf2::derive(
            ring::pbkdf2::PBKDF2_HMAC_SHA256,
            std::num::NonZeroU32::new(120_000).unwrap(),
            b"omniroute-federation-salt",
            token.as_bytes(),
            &mut hash,
        );
        hex::encode(hash)
    })
    .await
    .map_err(Into::into)
}
pub(super) async fn connect(app: App, bytes: &[u8]) -> Response {
    let Ok(mut v) = serde_json::from_slice::<Value>(bytes) else {
        return invalid("Invalid JSON body");
    };
    if let Some(err) = validate::invalid_fields(&v, &["name", "url", "apiKey"]) {
        return err;
    }
    let token = v["apiKey"].take().as_str().unwrap().to_owned();
    let hash = match server_hash(token).await {
        Ok(h) => h,
        Err(e) => return internal(e),
    };
    app.store.run(move|db|{
    let id=Uuid::new_v4().to_string();
    db.execute("INSERT INTO community_servers(id,name,url,api_key_hash) VALUES(?,?,?,?)",params![id,v["name"].as_str(),v["url"].as_str(),hash])?;
    Ok((StatusCode::CREATED,native::CORS,Json(json!({"server":{"id":id,"name":v["name"],"url":v["url"],"status":"connected","lastSyncAt":null,"errorMessage":null}}))).into_response())
 }).await.unwrap_or_else(internal)
}
pub(super) async fn federation(
    app: App,
    headers: &HeaderMap,
    endpoint: &str,
    q: &Params,
    bytes: &[u8],
) -> Response {
    let Some(token) = headers
        .get("authorization")
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
    else {
        return (
            StatusCode::UNAUTHORIZED,
            native::CORS,
            Json(json!({"error":"Missing authorization"})),
        )
            .into_response();
    };
    let hash = match server_hash(token.to_owned()).await {
        Ok(h) => h,
        Err(e) => return internal(e),
    };
    let body = if endpoint == "score" {
        Some(serde_json::from_slice::<Value>(bytes))
    } else {
        None
    };
    let q = q.clone();
    app.store.run(move|db|{
    let connected=db.query_row("SELECT EXISTS(SELECT 1 FROM community_servers WHERE api_key_hash=? AND status='connected')",[hash],|r|r.get::<_,bool>(0))?;
    if !connected{return Ok((StatusCode::FORBIDDEN,native::CORS,Json(json!({"error":"Invalid or unauthorized token"}))).into_response())}
    if let Some(body)=body{
        let Ok(v)=body else{return Ok(invalid("Invalid JSON body"))};
        let scope=v.get("scope").map_or(Some("global"),Value::as_str);
        let (Some(id),Some(score),Some(scope@("global"|"weekly"|"monthly")))=(v["apiKeyId"].as_str(),v["score"].as_f64(),scope)else{return Ok(invalid("Invalid request"))};
        db.execute("INSERT INTO leaderboard(api_key_id,scope,score) VALUES(?,?,?) ON CONFLICT(api_key_id,scope) DO UPDATE SET score=score+excluded.score,updated_at=datetime('now')",params![id,scope,score])?;
        return Ok(ok(json!({"success":true})))
    }
    let Some(limit)=leaderboard::limit(&q,100.)else{return Ok(invalid("'limit' must be an integer between 1 and 200"))};
    let entries=native::rows(db,"SELECT api_key_id,score FROM leaderboard WHERE scope=? ORDER BY score DESC,api_key_id LIMIT ?",params![param(&q,"scope").unwrap_or("global"),limit])?;
    Ok(ok(json!({"entries":entries})))
 }).await.unwrap_or_else(internal)
}
