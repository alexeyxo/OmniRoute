//! Native ElevenLabs generation and Fish Audio voice management.
mod validate;
use super::*;
use axum::body::{Body, to_bytes};
use std::time::Instant;
const FISH: &str = "/api/v1/providers/{provider}/voices";
const ITEM: &str = "/api/v1/providers/{provider}/voices/{voiceId}";
const VOICES: &str = "/api/v1/voices";
const POST_ROUTES: [&str; 8] = [
    "/api/v1/music",
    "/api/v1/music/stream",
    "/api/v1/music/detailed",
    "/api/v1/music/detailed/stream",
    "/api/v1/music/plan",
    "/api/v1/sound-generation",
    "/api/v1/text-to-speech/{voiceId}",
    "/api/v1/speech-to-text",
];
pub(super) fn routes() -> Router<App> {
    let mut r = Router::new()
        .route(FISH, get(handle).post(handle).options(options))
        .route(
            ITEM,
            get(handle).patch(handle).delete(handle).options(options),
        )
        .route(VOICES, get(handle).options(options));
    for path in POST_ROUTES {
        r = r.route(path, post(handle).options(options))
    }
    r
}
pub(super) fn matches(template: &str) -> bool {
    matches!(template, FISH | ITEM | VOICES) || POST_ROUTES.contains(&template)
}
async fn options() -> impl IntoResponse {
    (StatusCode::NO_CONTENT, CORS, ())
}
fn plain(status: StatusCode, message: &str) -> Response {
    (status, Json(relay::error_body(status.as_u16(), message))).into_response()
}
fn failure(status: StatusCode, message: &str) -> Response {
    let mut r = plain(status, message);
    for (k, v) in CORS {
        r.headers_mut().insert(k, HeaderValue::from_static(v));
    }
    r
}
fn valid_voice(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub(super) struct Account {
    pub(super) id: String,
    pub(super) secret: String,
}
pub(super) fn account(
    db: &Connection,
    secrets: &Secrets,
    provider: &str,
    allowed: &[String],
    pin: Option<&str>,
) -> Result<Result<Account, StatusCode>> {
    let mut select=db.prepare("SELECT id,api_key,access_token,
 COALESCE(unixepoch(rate_limited_until)*1000,CAST(rate_limited_until AS INTEGER),0)>unixepoch()*1000,
 COALESCE(unixepoch(NULLIF(token_expires_at,'')),unixepoch(NULLIF(expires_at,'')),unixepoch()+1)<=unixepoch()
 FROM provider_connections WHERE provider=? AND is_active=1 ORDER BY priority,id")?;
    let mut rows = select.query([provider])?;
    let mut status = StatusCode::UNAUTHORIZED;
    while let Some(row) = rows.next()? {
        let id = row.get::<_, String>(0)?;
        if !allowed.is_empty() && !allowed.contains(&id) || pin.is_some_and(|p| p != id) {
            if status != StatusCode::TOO_MANY_REQUESTS {
                status = StatusCode::FORBIDDEN
            }
            continue;
        }
        if row.get::<_, bool>(3)? {
            status = StatusCode::TOO_MANY_REQUESTS;
            continue;
        }
        for col in [1, 2] {
            if col == 2 && row.get::<_, bool>(4)? {
                continue;
            }
            if let Some(raw) = row.get::<_, Option<String>>(col)?.filter(|s| !s.is_empty()) {
                let secret = secrets.decode(raw)?;
                if !secret.is_empty() {
                    return Ok(Ok(Account { id, secret }));
                }
            }
        }
    }
    Ok(Err(status))
}
async fn handle(State(app): State<App>, req: Request) -> Response {
    let start = Instant::now();
    let (head, body) = req.into_parts();
    let policy = head.extensions.get::<keys::Policy>();
    let method = head.method;
    let path = head.uri.path().strip_prefix("/api/v1").unwrap_or_default();
    let fish = path.starts_with("/providers/");
    let provider = if fish { "fishaudio" } else { "elevenlabs" };
    let bad = |m: &str| failure(StatusCode::BAD_REQUEST, m);
    let content_type = head
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok());
    let dest = if fish {
        let mut parts = path.split('/').skip(2);
        let name = parts.next().unwrap_or_default();
        if name != "fishaudio" {
            return plain(
                StatusCode::BAD_REQUEST,
                &format!("Voice-model management is not supported for provider: {name}"),
            );
        }
        if method == Method::POST
            && !content_type
                .is_some_and(|s| s.to_ascii_lowercase().starts_with("multipart/form-data"))
        {
            return plain(
                StatusCode::BAD_REQUEST,
                "Fish Audio voice creation requires multipart/form-data",
            );
        }
        match parts.nth(1) {
            Some(id) if valid_voice(id) => format!("/model/{id}"),
            Some(_) => {
                return plain(StatusCode::BAD_REQUEST, "Invalid Fish Audio voice ID");
            }
            None => "/model".into(),
        }
    } else {
        if let Some(id) = path.strip_prefix("/text-to-speech/")
            && !valid_voice(id)
        {
            return bad("Invalid ElevenLabs voice ID");
        }
        format!("/v1{path}")
    };
    let query = head
        .uri
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let base = match head.extensions.get::<AudioFixturePort>() {
        Some(port) => format!("http://127.0.0.1:{}", port.0),
        None if fish => "https://api.fish.audio".into(),
        None => "https://api.elevenlabs.io".into(),
    };
    let mut upstream = app
        .client
        .request(method.clone(), format!("{base}{dest}{query}"));
    if let Some(v) = head.headers.get(header::ACCEPT) {
        upstream = upstream.header(header::ACCEPT, v)
    }
    let mut model = path.to_owned();
    let mut pin = None;
    if path.starts_with("/music") || path == "/sound-generation" {
        let Ok(bytes) = to_bytes(body, 32 * 1024 * 1024).await else {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        };
        let Ok(mut data) = serde_json::from_slice::<Value>(&bytes) else {
            return bad("Invalid JSON body");
        };
        if let Err(msg) = validate::check(path, &data) {
            return bad(&format!("Invalid ElevenLabs request: {msg}"));
        }
        let requested = data["model_id"]
            .as_str()
            .unwrap_or(if path == "/sound-generation" {
                "eleven_text_to_sound_v2"
            } else {
                "music_v1"
            });
        model = format!("elevenlabs/{requested}");
        if matches!(path, "/music" | "/sound-generation")
            && !requested.contains('/')
            && data["model_id"].is_string()
        {
            let rows = match app.store.run(admin::normalized_combos).await {
                Ok(rows) => rows,
                Err(e) => return internal(e),
            };
            if let Some(combo) = rows.iter().find(|c| c["name"] == requested) {
                if policy.is_some_and(|p| !p.allows_combo(requested)) {
                    return failure(StatusCode::FORBIDDEN, "Model not allowed");
                }
                let step = &combo["models"][0];
                let target = step
                    .as_str()
                    .or_else(|| step["model"].as_str())
                    .unwrap_or_default();
                let Some(id) = target.strip_prefix("elevenlabs/").filter(|s| !s.is_empty()) else {
                    return plain(
                        StatusCode::BAD_REQUEST,
                        &format!("The native /v1{path} endpoint requires an ElevenLabs target"),
                    );
                };
                pin = step["connectionId"].as_str().map(str::to_owned);
                model = target.into();
                data["model_id"] = id.into();
            } else if policy.is_some_and(|p| !p.allows(&model)) {
                return failure(StatusCode::FORBIDDEN, "Model not allowed");
            }
        } else if policy.is_some_and(|p| !p.allows(&model)) {
            return failure(StatusCode::FORBIDDEN, "Model not allowed");
        }
        upstream = upstream.json(&data);
    } else {
        if let Some(value) = content_type {
            upstream = upstream.header(header::CONTENT_TYPE, value)
        }
        if method == Method::POST || method == Method::PATCH {
            upstream = upstream.body(reqwest::Body::wrap_stream(body.into_data_stream()))
        }
    }
    if policy.is_some_and(|p| {
        p.provider.as_deref().is_some_and(|s| s != provider) || !p.restrictions.visible(false)
    }) {
        return failure(StatusCode::FORBIDDEN, "Provider not allowed");
    }
    let allowed = policy.map(|p| p.connections.clone()).unwrap_or_default();
    let Some(secrets) = app.shared.clone() else {
        return unsupported();
    };
    let account = match app
        .store
        .run(move |db| account(db, &secrets, provider, &allowed, pin.as_deref()))
        .await
    {
        Ok(Ok(a)) => a,
        Ok(Err(StatusCode::UNAUTHORIZED)) => {
            return failure(
                StatusCode::UNAUTHORIZED,
                &format!("No credentials for provider: {provider}"),
            );
        }
        Ok(Err(StatusCode::TOO_MANY_REQUESTS)) => {
            return failure(
                StatusCode::TOO_MANY_REQUESTS,
                "All connections rate limited",
            );
        }
        Ok(Err(status)) => return failure(status, "Connection not allowed"),
        Err(e) => return internal(e),
    };
    let upstream = if fish {
        upstream.bearer_auth(account.secret)
    } else {
        upstream.header("xi-api-key", account.secret)
    };
    let Ok(result) = upstream.send().await else {
        return failure(StatusCode::BAD_GATEWAY, "Provider request failed");
    };
    let status = result.status();
    if status.is_success() {
        let usage = !fish && method == Method::POST && !policy.is_some_and(|p| p.no_log);
        let key = policy.map(|p| p.id.clone());
        let name = policy.map(|p| p.name.clone());
        let latency = start.elapsed().as_millis() as i64;
        let id = account.id;
        let saved=app.store.run(move|db|{
            let reset="UPDATE provider_connections SET rate_limited_until=NULL,backoff_level=0,
              last_error=NULL,last_error_at=NULL,last_error_type=NULL,last_error_source=NULL
              WHERE id=? AND (rate_limited_until IS NULL OR unixepoch(rate_limited_until)<=unixepoch())";
            let record="INSERT INTO usage_history(api_key_id,api_key_name,provider,model,connection_id,
                tokens_input,tokens_output,status,success,latency_ms,timestamp)
                VALUES(?,?,?,?,?,0,0,?,1,?,strftime('%Y-%m-%dT%H:%M:%fZ','now'))";
 let tx=db.unchecked_transaction()?;
 tx.execute(reset,[&id])?;
 if usage{
 tx.execute(record,params![key,name,provider,model,id,status.as_u16(),latency])?;
 }
 tx.commit()?;Ok(())
 }).await;
        if let Err(e) = saved {
            eprintln!("Could not record audio request: {e}")
        }
    }
    let mut builder = Response::builder().status(status);
    for (k, v) in CORS {
        builder = builder.header(k, v)
    }
    for (k, v) in result.headers() {
        if matches!(
            k.as_str(),
            "content-type" | "content-disposition" | "retry-after"
        ) || if fish {
            k == "x-request-id"
        } else {
            matches!(k.as_str(), "request-id" | "character-cost" | "song-id")
        } {
            builder = builder.header(k, v)
        }
    }
    builder
        .body(Body::from_stream(result.bytes_stream()))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}
