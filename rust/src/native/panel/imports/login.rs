//! One-time dashboard-initiated browser sign-ins. No local account discovery.
use super::*;
use crate::native::preflight;
use sha2::{Digest, Sha256};
type Fixture = Option<axum::Extension<AudioFixturePort>>;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/providers/command-code/auth/start", post(command))
        .route(
            "/api/providers/command-code/auth/status",
            get(command).post(command),
        )
        .route("/api/providers/command-code/auth/apply", post(command))
        .route(preflight::CALLBACK, post(command))
        .route("/api/oauth/cursor/login/start", post(cursor))
        .route("/api/oauth/cursor/login/poll", post(cursor))
        .route("/api/oauth/cursor/login/cancel", post(cursor))
}
pub(super) fn unauthorized() -> Response {
    management::denied(StatusCode::UNAUTHORIZED, "Authentication required")
}
async fn command(
    State(app): State<App>,
    uri: Uri,
    h: HeaderMap,
    Query(q): Query<Params>,
    req: Request,
) -> Response {
    let callback = uri.path() == preflight::CALLBACK;
    if !auth::valid(&app, &h)
        && !(callback && h.get(header::ORIGIN).is_some_and(preflight::allowed))
    {
        return unauthorized();
    }
    let ctx = app.clone();
    let body = axum::body::to_bytes(req.into_body(), 10240).await;
    let mut res = match body {
        Err(_) => status(
            413,
            json!({"success":false,"error":"Request body too large"}),
        ),
        Ok(bytes) => {
            let v = if bytes.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&bytes).unwrap_or_default()
            };
            app.store
                .run(move |db| {
                    let tx = rusqlite::Transaction::new_unchecked(
                        db,
                        rusqlite::TransactionBehavior::Immediate,
                    )?;
                    let response = session(
                        &tx,
                        &ctx,
                        uri.path().rsplit('/').next().unwrap_or_default(),
                        &v,
                        q.get("state"),
                    )?;
                    if response.status().is_success() {
                        tx.commit()?
                    }
                    Ok(response)
                })
                .await
        }
    }
    .unwrap_or_else(internal);
    if callback {
        res.headers_mut().extend(preflight::callback_headers(h))
    }
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}
fn session(
    db: &Connection,
    app: &App,
    action: &str,
    v: &Value,
    query: Option<&String>,
) -> Result<Response> {
    let timestamp = now();
    db.execute("UPDATE command_code_auth_sessions SET encrypted_api_key=NULL,status='expired',updated_at=?1 WHERE expires_at<=?1 AND status IN('pending','received')",[&timestamp])?;
    if action == "start" {
        let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let expires = (Utc::now() + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        db.execute("INSERT INTO command_code_auth_sessions(id,state_hash,created_at,updated_at,expires_at) VALUES(?1,?2,?3,?3,?4)",params![Uuid::new_v4().to_string(),keys::secret::fingerprint(&state),timestamp,expires])?;
        let port = env::var("COMMAND_CODE_CALLBACK_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|n| (5959..=5968).contains(n))
            .unwrap_or(5959);
        let callback = format!("http://localhost:{port}/callback");
        let url = reqwest::Url::parse_with_params(
            "https://commandcode.ai/studio/auth/cli",
            [("callback", &callback), ("state", &state)],
        )?;
        return ok(
            json!({"state":state,"authUrl":url.as_str(),"callbackUrl":callback,"expiresAt":expires,"mode":"manual"}),
        );
    }
    let state = query
        .filter(|_| action == "status")
        .map_or_else(|| text(&v["state"]), String::as_str);
    let valid = (32..=512).contains(&state.len());
    let hash = keys::secret::fingerprint(state);
    let secret = app.shared.as_ref().unwrap();
    if action == "callback" {
        let key = text(&v["apiKey"]);
        let mut meta = json!({"receivedAt":timestamp});
        for k in ["userId", "userName", "keyName"] {
            if let Some(value) = v.get(k) {
                if !value.is_string() || text(value).len() > 256 {
                    return status(
                        400,
                        json!({"success":false,"error":"Invalid callback payload"}),
                    );
                }
                meta[k] = json!(text(value))
            }
        }
        if !valid || !(1..=4096).contains(&key.len()) {
            return status(
                400,
                json!({"success":false,"error":"Invalid callback payload"}),
            );
        }
        let encrypted = secret.encode(key)?;
        anyhow::ensure!(encrypted.starts_with("enc:v1:"), "Encryption required");
        if db.execute("UPDATE command_code_auth_sessions SET encrypted_api_key=?1,status='received',metadata_json=?2,received_at=?3,updated_at=?3 WHERE state_hash=?4 AND status='pending' AND expires_at>?3",params![encrypted,meta.to_string(),timestamp,hash])?!=1{return status(400,json!({"success":false,"error":"Invalid or expired state"}))}
    }
    if !valid {
        return fail(
            400,
            if action == "apply" {
                "Invalid apply payload"
            } else {
                "Invalid state"
            },
        );
    }
    let row=db.query_row("SELECT status,metadata_json,expires_at,received_at,applied_at FROM command_code_auth_sessions WHERE state_hash=?",[&hash],|r|Ok(json!({"status":r.get::<_,String>(0)?,"metadata":r.get::<_,Option<String>>(1)?.and_then(|s|serde_json::from_str::<Value>(&s).ok()),"expiresAt":r.get::<_,String>(2)?,"receivedAt":r.get::<_,Option<String>>(3)?,"appliedAt":r.get::<_,Option<String>>(4)?}))).optional()?;
    if action == "status" {
        return match row {
            Some(v) => ok(v),
            None => status(404, json!({"status":"not_found"})),
        };
    }
    let row = row.unwrap_or_default();
    if action == "callback" {
        return ok(
            json!({"success":true,"ok":true,"status":"received","expiresAt":row["expiresAt"],"metadata":row["metadata"]}),
        );
    }
    let prior = v["connectionId"].as_str();
    let mut name = text(&v["name"]).to_owned();
    if let Some(id) = prior {
        let Some((old,))=db.query_row("SELECT coalesce(name,'') FROM provider_connections WHERE id=? AND provider='command-code' AND auth_type='apikey'",[id],|r|Ok((r.get::<_,String>(0)?,))).optional()?else{return fail(404,"Command Code API-key connection not found")};
        if name.is_empty() {
            name = old
        }
    }
    let Some(encoded)=db.query_row("SELECT encrypted_api_key FROM command_code_auth_sessions WHERE state_hash=? AND status='received' AND expires_at>?",params![hash,timestamp],|r|r.get::<_,String>(0)).optional()?else{return fail(409,"No received Command Code API key for this state")};
    if name.is_empty() {
        name = row["metadata"]["keyName"]
            .as_str()
            .unwrap_or("Command Code")
            .to_owned()
    }
    let mut metadata = row["metadata"].clone();
    if let Some(map) = metadata.as_object_mut() {
        map.remove("receivedAt");
    }
    metadata["appliedAt"] = json!(timestamp);
    let data = json!({"authAssist":metadata});
    let c = if let Some(id) = prior {
        db.execute("UPDATE provider_connections SET name=?,api_key=?,test_status='unknown',is_active=1,priority=CASE WHEN ? THEN 1 ELSE priority END,provider_specific_data=json_patch(coalesce(provider_specific_data,'{}'),?),updated_at=? WHERE id=?",params![name,encoded,v["setDefault"]==true,data.to_string(),timestamp,id])?;
        json!({"id":id,"name":name,"provider":"command-code","authType":"apikey","isActive":true,"testStatus":"unknown"})
    } else {
        Account {
            provider: "command-code",
            name,
            kind: "apikey",
            key: &secret.decode(encoded)?,
            data: data.clone(),
            test: "unknown",
            ..Default::default()
        }
        .save(db, app, None)?
    };
    db.execute("UPDATE command_code_auth_sessions SET encrypted_api_key=NULL,status='applied',applied_at=?1,updated_at=?1 WHERE state_hash=?2",params![timestamp,hash])?;
    ok(json!({"status":"applied","connection":public_import(db,c,&data,prior.is_some())?}))
}
async fn cursor(
    State(app): State<App>,
    uri: Uri,
    h: HeaderMap,
    fixture: Fixture,
    b: Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return unauthorized();
    }
    let v: Value = serde_json::from_slice(&b).unwrap_or_default();
    let mut response = flow(&app, uri.path(), v, fixture)
        .await
        .unwrap_or_else(internal);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
async fn flow(app: &App, path: &str, v: Value, fixture: Fixture) -> Result<Response> {
    let secret = app.shared.clone().unwrap();
    if path.ends_with("/start") {
        let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let id = Uuid::new_v4().to_string();
        let uuid = Uuid::new_v4().to_string();
        let url = format!(
            "https://cursor.com/loginDeepControl?challenge={challenge}&uuid={uuid}&mode=login&redirectTarget=cli"
        );
        let k = keys::secret::fingerprint(&id);
        let sealed = secret.encode(&verifier)?;
        anyhow::ensure!(sealed.starts_with("enc:v1:"), "Encryption required");
        app.store.run(move |db| {
                db.execute("DELETE FROM key_value WHERE namespace='cursor_login' AND json_extract(value,'$.expires')<=unixepoch()",[])?;
                put(
                    db,
                    "cursor_login",
                    &k,
                    &json!({"uuid":uuid,"verifier":sealed,"expires":Utc::now().timestamp()+900}),
                )
        }).await?;
        return ok(json!({"success":true,"sessionId":id,"loginUrl":url,"expiresInSeconds":900}));
    }
    if text(&v["sessionId"]).is_empty() {
        return fail(400, "sessionId is required");
    }
    let key = keys::secret::fingerprint(text(&v["sessionId"]));
    if path.ends_with("/cancel") {
        let n=app.store.run(move|db|Ok(db.execute("DELETE FROM key_value WHERE namespace='cursor_login' AND key=? AND json_extract(value,'$.expires')>unixepoch()",[key])?)).await?;
        return ok(json!({"success":true,"cancelled":n==1}));
    }
    let k = key.clone();
    let session = app
        .store
        .run(move |db| getv(db, "cursor_login", &k))
        .await?;
    let expired = || {
        status(
            410,
            json!({"status":"expired","error":"Login session expired or not found. Start again."}),
        )
    };
    if session["expires"].as_i64().unwrap_or_default() <= Utc::now().timestamp() {
        return expired();
    }
    let verifier = secret.decode(text(&session["verifier"]).to_string())?;
    let u = crate::native::specialty::url("https://api2.cursor.sh/auth/poll", &fixture);
    let req = crate::native::specialty::client()?
        .get(u)
        .query(&[("uuid", text(&session["uuid"])), ("verifier", &verifier)]);
    let Ok((s, payload)) = crate::native::specialty::fetch(req).await else {
        return fail(502, "Cursor login failed");
    };
    if s == StatusCode::NOT_FOUND {
        return ok(json!({"status":"pending"}));
    }
    if !s.is_success()
        || text(&payload["accessToken"]).is_empty()
        || text(&payload["refreshToken"]).is_empty()
    {
        return status(
            502,
            json!({"status":"error","error":"Cursor auth response missing tokens"}),
        );
    }
    let ctx = app.clone();
    app.store.run(move |db| {
            let tx = db.unchecked_transaction()?;
            if tx.execute("DELETE FROM key_value WHERE namespace='cursor_login' AND key=? AND json_extract(value,'$.expires')>unixepoch()",[key])?!=1{return expired()}
            let access = text(&payload["accessToken"]);
            let c = claims(access);
            let email = text(&c["email"]);
            let expires = c["exp"]
                .as_i64()
                .and_then(|t| DateTime::from_timestamp(t.saturating_sub(300), 0))
                .unwrap_or_else(|| Utc::now() + chrono::Duration::hours(1));
            let a = Account {
                provider: "cursor",
                kind: "oauth",
                name: if email.is_empty() { "Cursor" } else { email }.to_owned(),
                access,
                email,
                refresh: text(&payload["refreshToken"]),
                expires: Some(expires.to_rfc3339()),
                data: json!({"authMethod":"deep_control","accountId":c["sub"]}),
                test: "active",
                ..Default::default()
            };
            let connection = a.save(&tx, &ctx, None)?;
            tx.commit()?;
            ok(
                json!({"status":"ok","success":true,"connection":{"id":connection["id"],"provider":"cursor","email":connection["email"]}}),
            )
    }).await
}
