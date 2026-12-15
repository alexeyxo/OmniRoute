// Authorization code and device flows used by OAuthModal. Only fixed provider
// endpoints receive OAuth tokens. The dashboard never receives the token.
mod device;
use super::*;
use axum::{extract::Path, http::Method};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
pub(crate) use device::Devices;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/oauth/kiro/import", post(kiro_import))
        .route("/api/oauth/kiro/social-authorize", get(kiro_authorize))
        .route("/api/oauth/kiro/social-exchange", post(kiro_exchange))
        .route("/api/oauth/{provider}/{action}", get(flow).post(flow))
        .route("/api/providers/{id}/refresh", post(refresh))
}
struct Client {
    id: String,
    name: String,
    auth: &'static str,
    token: &'static str,
    scope: &'static str,
    redirect: String,
}
fn configured(name: String) -> Option<Client> {
    let (auth, token, scope, redirect) = match name.as_str() {
        "claude" => (
            "https://claude.ai/oauth/authorize",
            "https://api.anthropic.com/v1/oauth/token",
            "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers",
            env::var("CLAUDE_CODE_REDIRECT_URI")
                .unwrap_or_else(|_| "https://platform.claude.com/oauth/code/callback".into()),
        ),
        "codex" => (
            "https://auth.openai.com/oauth/authorize",
            "https://auth.openai.com/oauth/token",
            "openid profile email offline_access",
            "http://localhost:1455/auth/callback".to_string(),
        ),
        "qwen" => (
            "https://chat.qwen.ai/api/v1/oauth2/device/code",
            "https://chat.qwen.ai/api/v1/oauth2/token",
            "openid profile email model.completion",
            String::new(),
        ),
        "kimi-coding" => (
            "https://auth.kimi.com/api/oauth/device_authorization",
            "https://auth.kimi.com/api/oauth/token",
            "",
            String::new(),
        ),
        _ => return None,
    };
    let key = format!("{}_OAUTH_CLIENT_ID", name.to_uppercase().replace('-', "_"));
    let id = env::var(&key)
        .ok()
        .or_else(|| {
            let file = std::fs::read_to_string(".env").ok()?;
            file.lines()
                .filter_map(|l| l.split_once('='))
                .find_map(|(k, v)| {
                    (k.trim() == key).then(|| v.trim().trim_matches(['"', '\'']).to_string())
                })
        })
        .filter(|s| !s.is_empty())?;
    Some(Client {
        id,
        name,
        auth,
        token,
        scope,
        redirect,
    })
}
pub fn provider(
    name: &str,
    token: &str,
    mut models: Vec<String>,
) -> Result<Option<config::Provider>> {
    let (alias, base, kind) = match name {
        "chatgpt" => ("chatgpt", "https://api.openai.com/v1", "openai-compatible"),
        "qwen" => ("qw", "https://portal.qwen.ai/v1", "openai-compatible"),
        "kimi-coding" => (
            "kmc",
            "https://api.kimi.com/coding/v1",
            "anthropic-compatible",
        ),
        "kiro" => (
            "kr",
            "https://codewhisperer.us-east-1.amazonaws.com",
            "openai-compatible",
        ),
        "claude" => ("cc", "https://api.anthropic.com/v1", "anthropic-compatible"),
        "codex" => (
            "cx",
            "https://chatgpt.com/backend-api/codex",
            "openai-compatible",
        ),
        _ => return Ok(None),
    };
    let mut registry: BTreeMap<String, Vec<String>> =
        serde_json::from_str(include_str!("../assets/oauth-models.json"))?;
    models.extend(registry.remove(name).unwrap_or_default());
    let mut p = config::dashboard_provider(
        name.into(),
        String::new(),
        Some((alias.into(), base.into(), kind.into())),
        models,
    )?
    .unwrap();
    if name == "kimi-coding" {
        let mut auth = HeaderValue::from_str(token)?;
        auth.set_sensitive(true);
        p.headers.insert("x-api-key", auth);
        p.headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("claude-code-20250219,interleaved-thinking-2025-05-14"),
        );
        return Ok(Some(p));
    }
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))?;
    auth.set_sensitive(true);
    p.headers.insert("authorization", auth);
    if name == "claude" {
        p.headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("oauth-2025-04-20"),
        );
    } else if name == "qwen" {
        p.headers.insert(
            "x-dashscope-authtype",
            HeaderValue::from_static("qwen-oauth"),
        );
        p.headers.insert(
            "x-dashscope-cachecontrol",
            HeaderValue::from_static("enable"),
        );
    } else if name == "kiro" {
        for (key, value) in [
            ("accept", "application/vnd.amazon.eventstream"),
            (
                "x-amz-target",
                "AmazonCodeWhispererStreamingService.GenerateAssistantResponse",
            ),
            ("amz-sdk-request", "attempt=1; max=3"),
            ("x-amzn-bedrock-cache-control", "enable"),
            ("anthropic-beta", "prompt-caching-2024-07-31"),
        ] {
            p.headers.insert(key, HeaderValue::from_static(value));
        }
        for m in p.models.values_mut() {
            m.context = Some(200000);
        }
        p.kiro_profile = Some(String::new());
    } else {
        p.headers.insert(
            "openai-beta",
            HeaderValue::from_static("responses=experimental"),
        );
    }
    Ok(Some(p))
}
async fn flow(
    State(app): State<App>,
    Path((name, action)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
    method: Method,
    body: axum::body::Bytes,
) -> Response {
    let Some(c) = configured(name) else {
        return bad("This OAuth provider is not configured in the Rust server");
    };
    if matches!(c.name.as_str(), "qwen" | "kimi-coding") {
        return device::flow(app, c, &action, method, body).await;
    }
    if action == "authorize" && method == Method::GET {
        let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 48]>());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let state = hex::encode(rand::random::<[u8; 32]>());
        let mut url = reqwest::Url::parse(c.auth).unwrap();
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", &c.id),
            ("redirect_uri", &c.redirect),
            ("scope", c.scope),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        if c.name == "claude" {
            url.query_pairs_mut()
                .append_pair("code", "true")
                .append_pair("prompt", "login");
        }
        let pending = (state.clone(), c.name.clone(), challenge.clone());
        if let Err(e) = app
            .store
            .run(move |db| {
                db.execute("DELETE FROM native_oauth WHERE expires<=unixepoch()", [])?;
                db.execute(
                    "INSERT INTO native_oauth VALUES(?,?,?,unixepoch()+600)",
                    params![pending.0, pending.1, pending.2],
                )?;
                Ok(())
            })
            .await
        {
            return internal(e);
        }
        // Claude uses a fixed OAuth redirect upstream. The dashboard separately
        // supplies its callback address, which never changes the token destination.
        let callback = if c.name == "claude" {
            query
                .get("redirect_uri")
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("http://localhost:8080/callback")
        } else {
            &c.redirect
        };
        return Json(json!({"authUrl":url.as_str(),"state":state,"codeVerifier":verifier,"codeChallenge":challenge,"redirectUri":callback,"flowType":"authorization_code_pkce","callbackHost":"localhost","callbackPath":if c.name=="codex"{"/auth/callback"}else{"/callback"}})).into_response();
    }
    if action != "exchange" || method != Method::POST {
        return bad("Use manual authorization code flow");
    }
    let data: Value = serde_json::from_slice(&body).unwrap_or_default();
    let (Some(code), Some(verifier), Some(state)) = (
        data["code"].as_str(),
        data["codeVerifier"].as_str(),
        data["state"].as_str(),
    ) else {
        let issues = validation::string_issues(&data, &["code", "redirectUri"]);
        if !issues.is_empty() {
            return validation::invalid(issues);
        }
        return bad("Incomplete OAuth session");
    };
    let code = code.split('#').next().unwrap_or_default();
    if code.is_empty()
        || data["redirectUri"].as_str().is_none_or(str::is_empty)
        || (c.name != "claude" && data["redirectUri"] != c.redirect)
    {
        return bad("Invalid OAuth callback");
    }
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
    let pair = (state.to_owned(), c.name.clone());
    match app.store.run(move|db|{
        Ok(db.execute("DELETE FROM native_oauth WHERE state=? AND provider=? AND challenge=? AND expires>unixepoch()",params![pair.0,pair.1,challenge])?)
    }).await{Ok(1)=>{},Ok(_)=>return bad("Invalid or expired authorization"),Err(e)=>return internal(e)}
    let mut form = json!({"code":code,"code_verifier":verifier,"grant_type":"authorization_code","redirect_uri":c.redirect,"client_id":c.id});
    if c.name == "claude" {
        form["state"] = state.into()
    }
    tokens(app, c, form, None).await
}
async fn refresh(State(app): State<App>, Path(id): Path<String>) -> Response {
    let key = id.clone();
    let auth_type = app
        .store
        .run(move |db| {
            Ok(db
                .query_row(
                    "SELECT auth_type FROM provider_connections WHERE id=?",
                    [key],
                    |r| r.get::<_, String>(0),
                )
                .optional()?)
        })
        .await;
    match auth_type {
        Err(e) => internal(e),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"Connection not found"})),
        )
            .into_response(),
        Ok(Some(name)) if name != "oauth" => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Only OAuth connections support manual token refresh"})),
        )
            .into_response(),
        _ => renew(app, id, None).await,
    }
}
pub async fn renew(app: App, id: String, scheduled: Option<String>) -> Response {
    let locks = &app.server.as_ref().unwrap().refresh_locks;
    let slot = Sha256::digest(id.as_bytes())[0] as usize % locks.len();
    let _lock = locks[slot].lock().await;
    let key = id.clone();
    let secrets = app.shared.clone().unwrap();
    let pair=app.store.run(move|db|{
        let row=db.query_row("SELECT provider,refresh_token FROM provider_connections WHERE id=?1 AND auth_type='oauth' AND length(refresh_token)>0
            AND (?2 IS NULL OR (refresh_token=?2 AND is_active=1 AND coalesce(health_check_interval,60)>0))",params![key,scheduled],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
        if let Some((p,encoded))=row{Ok(Some((p,secrets.decode(encoded.clone())?,encoded)))}else{Ok(None)}
    }).await;
    let (name, token, previous) = match pair {
        Ok(Some(pair)) => pair,
        Ok(None) => return admin::missing(),
        Err(e) => return internal(e),
    };
    let existing = Some(Existing { id, previous });
    if name == "kiro" {
        return kiro_tokens(
            app.clone(),
            existing,
            json!({"refreshToken":token}),
            "social".to_string(),
        )
        .await;
    }
    let Some(c) = configured(name) else {
        return bad("OAuth provider not configured");
    };
    let form = json!({"client_id":c.id,"refresh_token":token,"grant_type":"refresh_token"});
    tokens(app.clone(), c, form, existing).await
}
async fn tokens(app: App, c: Client, form: Value, existing: Option<Existing>) -> Response {
    let req = app
        .client
        .post(crate::endpoint(c.token))
        .header("accept", "application/json")
        .timeout(Duration::from_secs(20));
    let req = device::headers(req, &c.name, &app.server.as_ref().unwrap().machine);
    let req = if c.name == "claude" {
        req.json(&form)
    } else {
        req.form(&form)
    };
    let Ok(response) = req.send().await else {
        return error(StatusCode::BAD_GATEWAY, "Token service unavailable");
    };
    if !response.status().is_success() {
        return bad("Provider rejected grant");
    }
    let Ok(data) = response.json::<Value>().await else {
        return bad("Invalid token payload");
    };
    let secret = app.shared.clone().unwrap();
    app.store
        .run(move |db| save_grant(db, &secret, &c.name, existing, &data, None))
        .await
        .unwrap_or_else(internal)
}

struct Existing {
    id: String,
    previous: String,
}
fn save_grant(
    db: &rusqlite::Connection,
    secret: &Secrets,
    provider: &str,
    existing: Option<Existing>,
    data: &Value,
    metadata: Option<Value>,
) -> Result<Response> {
    let Some(access) = data["access_token"]
        .as_str()
        .or(data["accessToken"].as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return Ok(bad("Missing access token"));
    };
    let access = secret.encode(access)?;
    let refresh = data["refresh_token"]
        .as_str()
        .or(data["refreshToken"].as_str())
        .filter(|s| !s.is_empty())
        .map(|s| secret.encode(s))
        .transpose()?;
    let now = chrono::Utc::now();
    let expiry = now
        + chrono::Duration::seconds(
            data["expires_in"]
                .as_i64()
                .or(data["expiresIn"].as_i64())
                .unwrap_or(3600)
                .clamp(1, 31536000),
        );
    let new_grant = existing.is_none();
    let tx = db.unchecked_transaction()?;
    let (id, previous) = if let Some(grant) = existing {
        (grant.id, Some(grant.previous))
    } else {
        let id = uuid::Uuid::new_v4().to_string();
        let label = metadata
            .as_ref()
            .and_then(|m| m["authMethod"].as_str())
            .map(|m| format!("Kiro {m}"))
            .unwrap_or_else(|| format!("{provider} OAuth"));
        tx.execute("INSERT INTO provider_connections(id,provider,name,auth_type,is_active,provider_specific_data,created_at,updated_at) VALUES(?,?,?,'oauth',1,?,?,?)",
            params![id,provider,format!("{label} {}",&id[..8]),metadata.map(|m|m.to_string()),now.to_rfc3339(),now.to_rfc3339()])?;
        (id, None)
    };
    let n=tx.execute("UPDATE provider_connections SET access_token=?1,refresh_token=coalesce(?2,refresh_token),expires_at=?3,token_expires_at=?3,
        last_health_check_at=?4,updated_at=?4,test_status='active',last_error=NULL,last_error_type=NULL,last_error_at=NULL
        WHERE id=?5 AND provider=?6 AND auth_type='oauth' AND refresh_token IS ?7",
        params![access,refresh,expiry.to_rfc3339(),now.to_rfc3339(),id,provider,previous])?;
    if n != 1 {
        return Ok(error(
            StatusCode::CONFLICT,
            "Connection changed during grant exchange",
        ));
    }
    tx.execute(
        "DELETE FROM native_refresh_failures WHERE connection_id=?",
        [&id],
    )?;
    tx.commit()?;
    if new_grant {
        return Ok(
            Json(json!({"success":true,"connection":{"id":id,"provider":provider}}))
                .into_response(),
        );
    }
    Ok(Json(json!({"success":true,"connectionId":id,"provider":provider,"expiresAt":expiry,"refreshedAt":now})).into_response())
}

const KIRO_BASE: &str = "https://prod.us-east-1.auth.desktop.kiro.dev";
type Fixture = Option<axum::Extension<AudioFixturePort>>;

async fn kiro_device(
    app: &App,
    fixture: Fixture,
    action: &str,
    mut input: Value,
) -> Result<(StatusCode, Value)> {
    let base = fixture
        .map(|f| {
            format!(
                "http://127.0.0.1:{}/prod.us-east-1.auth.desktop.kiro.dev",
                f.0.0
            )
        })
        .unwrap_or_else(|| KIRO_BASE.into());
    input["clientId"] =
        json!(env::var("KIRO_OAUTH_CLIENT_ID").unwrap_or_else(|_| "kiro-cli".into()));
    let response = app
        .client
        .post(crate::endpoint(&format!("{base}/oauth/device/{action}")))
        .timeout(Duration::from_secs(20))
        .json(&input)
        .send()
        .await?;
    Ok((response.status(), response.json().await?))
}

async fn kiro_authorize(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    fixture: Fixture,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let provider = match query.get("provider").map(String::as_str) {
        Some("google") => "Google",
        Some("github") => "Github",
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Invalid provider. Use 'google' or 'github'"})),
            )
                .into_response();
        }
    };
    let Ok((status, v)) = kiro_device(
        &app,
        fixture,
        "authorization",
        json!({"loginProvider":provider}),
    )
    .await
    else {
        return error(StatusCode::BAD_GATEWAY, "Kiro service unavailable");
    };
    if !status.is_success()
        || !v["verificationUriComplete"]
            .as_str()
            .is_some_and(|s| s.starts_with("https://"))
        || !v["deviceCode"].is_string()
    {
        return error(StatusCode::BAD_GATEWAY, "Device authorization failed");
    }
    let seconds =
        |k: &str, default: u64| v[k].as_u64().filter(|n| *n > 0).unwrap_or(default) / 1000;
    Json(json!({"authUrl":v["verificationUriComplete"],"deviceCode":v["deviceCode"],"userCode":v["userCode"],"expiresIn":seconds("expiresInMilliseconds",300000),"interval":seconds("intervalInMilliseconds",5000),"provider":provider.to_lowercase()})).into_response()
}

async fn kiro_exchange(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    fixture: Fixture,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let Ok(data) = serde_json::from_slice::<Value>(&bytes) else {
        return validation::invalid(vec![json!({"field":"body","message":"Invalid JSON body"})]);
    };
    let mut issues = validation::string_issues(&data, &["deviceCode"]);
    if data["deviceCode"] == "" {
        issues.push(json!({"field":"deviceCode","message":"Missing deviceCode or provider"}));
    }
    if !matches!(data["provider"].as_str(), Some("google" | "github")) {
        issues.push(validation::choice("provider", &["google", "github"]));
    }
    if data.get("targetProvider").is_some()
        && !matches!(data["targetProvider"].as_str(), Some("kiro" | "amazon-q"))
    {
        issues.push(validation::choice("targetProvider", &["kiro", "amazon-q"]));
    }
    if !issues.is_empty() {
        return validation::invalid(issues);
    }
    let Ok((status, v)) = kiro_device(
        &app,
        fixture,
        "poll",
        json!({"deviceCode":data["deviceCode"]}),
    )
    .await
    else {
        return error(StatusCode::BAD_GATEWAY, "Kiro service unavailable");
    };
    let progress = v["error"].as_str().or(v["status"].as_str());
    if matches!(progress, Some("authorization_pending" | "slow_down")) {
        return Json(json!({"success":false,"pending":true,"error":progress})).into_response();
    }
    if !status.is_success() || v["error"].is_string() {
        let code = if status.is_client_error() || status.is_server_error() {
            status
        } else {
            StatusCode::BAD_REQUEST
        };
        return (code,Json(json!({"success":false,"pending":false,"error":v["error"].as_str().filter(|s|!s.is_empty()).unwrap_or("authorization_failed")}))).into_response();
    }
    if !v["accessToken"].as_str().is_some_and(|s| !s.is_empty()) {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"success":false,"pending":false,"error":"invalid_token_response"})),
        )
            .into_response();
    }
    let provider = data["targetProvider"].as_str().unwrap_or("kiro").to_owned();
    let metadata = json!({"authMethod":"imported","provider":if data["provider"]=="google"{"Google"}else{"Github"},"profileArn":v["profileArn"]});
    let secret = app.shared.clone().unwrap();
    app.store
        .run(move |db| save_grant(db, &secret, &provider, None, &v, Some(metadata)))
        .await
        .unwrap_or_else(internal)
}
// Accept only a grant explicitly submitted by an authenticated administrator.
// No local account discovery. The provider validates the grant before storage.
async fn kiro_import(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let Ok(input) = serde_json::from_slice::<Value>(&bytes) else {
        return validation::invalid(vec![json!({"field":"body","message":"Invalid JSON body"})]);
    };
    let Some(token) = input["refreshToken"].as_str().map(str::trim) else {
        return validation::invalid(validation::string_issues(&input, &["refreshToken"]));
    };
    if token.is_empty() {
        return validation::invalid(vec![
            json!({"field":"refreshToken","message":"Refresh token is required"}),
        ]);
    }
    kiro_tokens(app, None, json!({"refreshToken":token}), "imported".into()).await
}
async fn kiro_tokens(
    app: App,
    existing: Option<Existing>,
    form: Value,
    method: String,
) -> Response {
    let path = if existing.is_some() || method == "imported" {
        "refreshToken"
    } else {
        "oauth/token"
    };
    let response = app
        .client
        .post(crate::endpoint(&format!("{KIRO_BASE}/{path}")))
        .timeout(Duration::from_secs(20))
        .json(&form)
        .send()
        .await;
    let Ok(response) = response else {
        return error(StatusCode::BAD_GATEWAY, "Kiro service unavailable");
    };
    if !response.status().is_success() {
        return bad("Kiro rejected authorization");
    }
    let Ok(mut data) = response.json::<Value>().await else {
        return bad("Invalid Kiro response");
    };
    let secret = app.shared.clone().unwrap();
    if !data.is_object() {
        return bad("Invalid Kiro response");
    }
    if method == "imported" && data["refreshToken"].as_str().is_none_or(str::is_empty) {
        data["refreshToken"] = form["refreshToken"].clone();
    }
    let label = match method.as_str() {
        "imported" => "Imported",
        "google" => "Google",
        "github" => "Github",
        _ => "Social",
    };
    let metadata = json!({"authMethod":method,"provider":label,"profileArn":data["profileArn"]});
    app.store
        .run(move |db| save_grant(db, &secret, "kiro", existing, &data, Some(metadata)))
        .await
        .unwrap_or_else(internal)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_preserves_refresh_grant_and_rejects_stale_updates() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(include_str!("../schema/001_initial_schema.sql"))?;
        db.execute_batch(maintenance::SCHEMA)?;
        let sec = Secrets::new(None)?;
        for provider in ["claude", "codex", "kiro"] {
            let new = json!({"access_token":"first","refresh_token":"refresh-a","expires_in":1200});
            assert_eq!(
                save_grant(&db, &sec, provider, None, &new, None)?.status(),
                200
            );
            let id: String = db.query_row(
                "SELECT id FROM provider_connections WHERE provider=?",
                [provider],
                |r| r.get(0),
            )?;
            db.execute("INSERT INTO native_refresh_failures VALUES(?,1,0)", [&id])?;
            let previous = || {
                Some(Existing {
                    id: id.clone(),
                    previous: "refresh-a".into(),
                })
            };
            let partial = json!({"access_token":"second","refresh_token":"","expires_in":1800});
            assert_eq!(
                save_grant(&db, &sec, provider, previous(), &partial, None)?.status(),
                200
            );
            let rotated =
                json!({"accessToken":"third","refreshToken":"refresh-b","expiresIn":3600});
            assert_eq!(
                save_grant(&db, &sec, provider, previous(), &rotated, None)?.status(),
                200
            );
            assert_eq!(
                save_grant(&db, &sec, provider, previous(), &partial, None)?.status(),
                409
            );
            assert!(db.query_row("SELECT access_token='third' AND refresh_token='refresh-b' AND last_health_check_at IS NOT NULL AND expires_at=token_expires_at AND unixepoch(expires_at)>unixepoch()+3500 FROM provider_connections WHERE id=?",[id],|r|r.get::<_,bool>(0))?);
            assert_eq!(
                db.query_row("SELECT count(*) FROM native_refresh_failures", [], |r| r
                    .get::<_, u64>(0))?,
                0
            );
        }
        Ok(())
    }
}
