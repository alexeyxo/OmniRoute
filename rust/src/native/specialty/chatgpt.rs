//! Same-origin, user-initiated ChatGPT OAuth. An attempt is only claimable
//! by its creator, once. All remote URLs are fixed independently of the callback.
use super::*;
use anyhow::ensure;
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::Utc;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::Jwk};
use sha2::{Digest, Sha256};
const ISSUER: &str = "https://auth.openai.com";
const RESOURCE: &str = "https://api.openai.com/v1";
const EXPIRED: &str = "This sign-in expired or was already used. Start again.";
const INVALID: &str = "Invalid ChatGPT sign-in request.";
const PASTE: &str = "Paste the complete callback URL from this sign-in, including code, state and client_id if present. If access was denied, start again.";
const FAILED: &str =
    "ChatGPT sign-in could not be completed or verified. Start again with the same account.";
#[derive(Default)]
pub(crate) struct SignIns(Mutex<BTreeMap<String, Attempt>>);
#[derive(Clone)]
struct Attempt {
    owner: String,
    origin: String,
    nonce: String,
    verifier: String,
    redirect: String,
    expires: i64,
    registration: Option<(String, String, String)>,
    phase: &'static str,
    warning: Option<&'static str>,
}
pub(super) fn routes() -> Router<App> {
    Router::new().route("/api/oauth/chatgpt/session", post(handle))
}
fn reply(v: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
}
fn random() -> String {
    B64.encode(rand::random::<[u8; 32]>())
}
fn callback(raw: &str, state: &str, a: &Attempt) -> Option<(String, String)> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || format!("{}{}", url.origin().ascii_serialization(), url.path()) != a.redirect
    {
        return None;
    }
    let mut params = QueryMap::new();
    for (k, v) in url.query_pairs() {
        if matches!(k.as_ref(), "code" | "state" | "client_id" | "error")
            && params.insert(k.into_owned(), v.into_owned()).is_some()
        {
            return None;
        }
    }
    if params.contains_key("error") || params.get("state")? != state {
        return None;
    }
    let code = params.remove("code")?;
    let client = params.remove("client_id");
    if code.trim().is_empty()
        || code.len() > 8192
        || client
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 200)
    {
        return None;
    }
    Some((code, client.unwrap_or_default()))
}
fn client_id<'a>(a: &'a Attempt, returned: &'a str) -> Option<&'a str> {
    let id = if let Some((_, id, _)) = &a.registration {
        if !returned.is_empty() && returned != id {
            return None;
        }
        id.as_str()
    } else {
        returned
    };
    let tail = id.strip_prefix("oaiapp_")?;
    (!tail.is_empty()
        && tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some(id)
}
fn valid(v: &Value) -> bool {
    let bounded = |k: &str, min: usize, max: usize| {
        v[k].as_str()
            .is_some_and(|s| (min..=max).contains(&s.encode_utf16().count()))
    };
    match string(&v["action"]) {
        "start" => {
            v["port"]
                .as_u64()
                .is_some_and(|p| (1024..=65535).contains(&p))
                && (v.get("connectionId").is_none() || bounded("connectionId", 1, 200))
        }
        "complete" => {
            bounded("state", 0, 2000)
                && bounded("code", 1, 8192)
                && (v.get("clientId").is_none() || bounded("clientId", 0, 200))
        }
        "complete-url" => bounded("state", 1, 2000) && bounded("callbackUrl", 1, 16384),
        "status" | "cancel" => bounded("state", 0, 2000),
        _ => false,
    }
}
async fn handle(State(app): State<App>, fixture: Fixture, h: HeaderMap, b: Bytes) -> Response {
    let origin = h
        .get(header::ORIGIN)
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default();
    let Ok(site) = url::Url::parse(origin) else {
        return plain(403, "Same-origin browser sign-in required.");
    };
    if site.origin().ascii_serialization() != origin
        || h.get(header::HOST).and_then(|s| s.to_str().ok())
            != origin.split_once("://").map(|(_, s)| s)
        || !(site.scheme() == "https"
            || site.scheme() == "http"
                && matches!(site.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
    {
        return plain(403, "Open the dashboard over HTTPS or on localhost.");
    }
    let cookie = h
        .get(header::COOKIE)
        .and_then(|s| s.to_str().ok())
        .and_then(|s| {
            s.split(';')
                .map(str::trim)
                .find(|s| s.starts_with("auth_token="))
        });
    let Some(identity) = cookie
        .filter(|_| auth::valid(&app, &h))
        .or_else(|| h.get(header::AUTHORIZATION)?.to_str().ok())
    else {
        return plain(401, "Sign in to the dashboard first.");
    };
    let owner = keys::secret::fingerprint(identity);
    let v: Value = serde_json::from_slice(&b).unwrap_or_default();
    if !valid(&v) {
        return plain(400, INVALID);
    }
    let action = string(&v["action"]);
    let state = string(&v["state"]);
    let store = &app.server.as_ref().unwrap().sign_ins.0;
    let now = Utc::now().timestamp_millis();
    if action == "start" {
        if !app.shared.as_ref().is_some_and(|s| s.enabled()) {
            return plain(
                503,
                "Enable credential encryption before connecting ChatGPT.",
            );
        }
        return start(&app, owner, origin, &v)
            .await
            .unwrap_or_else(|_| plain(503, "Unable to start ChatGPT sign-in. Try again shortly."));
    }
    let mut entries = store.lock().await;
    entries.retain(|_, a| a.expires >= now);
    let entry = entries
        .get_mut(state)
        .filter(|a| a.owner == owner && a.origin == origin);
    if matches!(action, "status" | "cancel") {
        let mut out = json!({"phase":"expired"});
        if let Some(a) = entry {
            if action == "cancel" && a.phase == "pending" {
                entries.remove(state);
            } else {
                out["phase"] = json!(a.phase);
                if let Some(w) = a.warning {
                    out["warning"] = json!(w)
                }
            }
        }
        return reply(out);
    }
    if !app.shared.as_ref().is_some_and(|s| s.enabled()) {
        return plain(
            503,
            "Enable credential encryption before connecting ChatGPT.",
        );
    }
    let Some(a) = entry.filter(|a| a.phase == "pending") else {
        return plain(400, EXPIRED);
    };
    let (code, returned) = if action == "complete-url" {
        let Some(pair) = callback(string(&v["callbackUrl"]), state, a)
            .filter(|(_, id)| client_id(a, id).is_some())
        else {
            return plain(400, PASTE);
        };
        pair
    } else {
        (
            string(&v["code"]).to_owned(),
            string(&v["clientId"]).to_owned(),
        )
    };
    a.phase = "completing";
    let attempt = a.clone();
    drop(entries);
    let result = complete(&app, &fixture, &attempt, &code, &returned).await;
    let mut entries = store.lock().await;
    let Some(entry) = entries.get_mut(state) else {
        return plain(400, EXPIRED);
    };
    let Ok((allowed, warning)) = result else {
        entry.phase = "failed";
        return plain(400, FAILED);
    };
    entry.phase = "done";
    entry.warning = warning;
    let mut out = json!({"success":true,"planAuthorized":allowed});
    if let Some(w) = warning {
        out["warning"] = json!(w)
    }
    reply(out)
}
async fn start(app: &App, owner: String, origin: &str, v: &Value) -> Result<Response> {
    let id = string(&v["connectionId"]).to_owned();
    let existing = !id.is_empty();
    let (host, registration) = app
        .store
        .run(move |db| {
            let reg = if id.is_empty() {
                None
            } else {
                let psd = db
                    .query_row("SELECT provider_specific_data FROM provider_connections WHERE id=? AND provider='chatgpt'", [&id], |r| r.get::<_, Option<String>>(0))
                    .optional()?
                    .flatten()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or_default();
                psd["clientId"]
                    .as_str()
                    .zip(psd["subject"].as_str())
                    .map(|(c, s)| (id, c.to_owned(), s.to_owned()))
            };
            db.execute(
                "INSERT OR IGNORE INTO key_value(namespace,key,value) VALUES('chatgpt','hostId',?)",
                [json!(format!("urn:uuid:{}", uuid::Uuid::new_v4())).to_string()],
            )?;
            Ok((panel::getv(db, "chatgpt", "hostId")?, reg))
        })
        .await?;
    if existing && registration.is_none() {
        return Ok(plain(400, "Invalid ChatGPT registration."));
    }
    let state = format!("siwc.{}.{}", B64.encode(origin), random());
    let expires = Utc::now().timestamp_millis() + 600000;
    let a = Attempt {
        owner,
        origin: origin.to_string(),
        expires,
        nonce: random(),
        verifier: random(),
        redirect: format!("http://127.0.0.1:{}/auth/callback", v["port"]),
        registration,
        phase: "pending",
        warning: None,
    };
    let mut uri = url::Url::parse(&format!("{ISSUER}/api/accounts/authorize"))?;
    if let Some((_, c, _)) = &a.registration {
        uri.query_pairs_mut().append_pair("client_id", c);
    } else {
        uri.query_pairs_mut()
            .append_pair("client_id", "dynamic_agent_client")
            .append_pair("agent_name_hint", "OmniRoute");
    }
    uri.query_pairs_mut().extend_pairs([
        ("ext_agent_host_id", string(&host)),
        ("response_type", "code"),
        ("redirect_uri", &a.redirect),
        (
            "scope",
            "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
        ),
        ("resource", RESOURCE),
        ("state", &state),
        ("nonce", &a.nonce),
        ("code_challenge_method", "S256"),
        (
            "code_challenge",
            &B64.encode(Sha256::digest(a.verifier.as_bytes())),
        ),
    ]);
    let mut entries = app.server.as_ref().unwrap().sign_ins.0.lock().await;
    entries.retain(|_, a| a.expires >= expires - 600000);
    ensure!(entries.len() < 100);
    entries.insert(state.clone(), a);
    Ok(reply(
        json!({"authUrl":uri.as_str(),"state":state,"expiresAt":expires}),
    ))
}

fn identity(jwt: &str, jwks: &Value, id: &str, a: &Attempt) -> Result<Value> {
    let header = decode_header(jwt)?;
    ensure!(header.alg == Algorithm::RS256);
    let kid = header.kid.ok_or_else(|| anyhow::anyhow!("No key id"))?;
    let mut check = Validation::new(Algorithm::RS256);
    check.set_audience(&[id]);
    check.set_issuer(&[ISSUER]);
    check.set_required_spec_claims(&["iss", "aud", "sub", "exp"]);
    check.leeway = 0;
    check.validate_nbf = true;
    let jwk = arr(&jwks["keys"])
        .iter()
        .find(|k| {
            k["kid"] == kid
                && k["kty"] == "RSA"
                && k.get("use").is_none_or(|v| v == "sig")
                && k.get("alg").is_none_or(|v| v == "RS256")
        })
        .ok_or_else(|| anyhow::anyhow!("Unknown key"))?;
    let key = DecodingKey::from_jwk(&serde_json::from_value::<Jwk>(jwk.clone())?)?;
    let v = decode::<Value>(jwt, &key, &check)?.claims;
    ensure!(v["nonce"] == a.nonce && v["iat"].is_number() && nonempty(&v["sub"]));
    if let Some((_, _, subject)) = &a.registration {
        ensure!(v["sub"] == *subject)
    }
    Ok(v)
}
async fn complete(
    app: &App,
    fixture: &Fixture,
    a: &Attempt,
    code: &str,
    returned: &str,
) -> Result<(bool, Option<&'static str>)> {
    let id = client_id(a, returned).ok_or_else(|| anyhow::anyhow!("Missing registration"))?;
    let http = client()?;
    let (status, t) = fetch(
        http.post(url(&format!("{ISSUER}/api/accounts/oauth/token"), fixture))
            .timeout(Duration::from_secs(30))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", id),
                ("code", code),
                ("code_verifier", &a.verifier),
                ("redirect_uri", &a.redirect),
                ("resource", RESOURCE),
            ]),
    )
    .await?;
    ensure!(
        status.is_success()
            && ["access_token", "refresh_token", "id_token"]
                .iter()
                .all(|k| nonempty(&t[*k]))
            && string(&t["token_type"]).eq_ignore_ascii_case("bearer")
            && t["scope"].is_string()
    );
    let seconds = t["expires_in"].as_i64().unwrap_or_default();
    ensure!(seconds > 0);
    let now = Utc::now();
    let expiry = chrono::Duration::try_seconds(seconds)
        .and_then(|span| now.checked_add_signed(span))
        .ok_or_else(|| anyhow::anyhow!("Invalid lifetime"))?
        .to_rfc3339();
    let (status, jwks) =
        fetch(http.get(url(&format!("{ISSUER}/.well-known/jwks.json"), fixture))).await?;
    ensure!(status.is_success());
    let claims = identity(string(&t["id_token"]), &jwks, id, a)?;
    let scopes = string(&t["scope"]).split_whitespace().collect::<Vec<_>>();
    let allowed = scopes.contains(&"chatgpt.tokens.use.direct");
    let data = json!({"issuer":ISSUER,"subject":claims["sub"],"clientId":id,"scopes":scopes,"earliestRefreshAt":t["earliest_refresh_at"],"expiredRetry":null,"refreshCircuit":null,"autoFetchModels":true});
    let stored = app.shared.as_ref().unwrap();
    let access = stored.encode(string(&t["access_token"]))?;
    let refresh = stored.encode(string(&t["refresh_token"]))?;
    let identity = stored.encode(string(&t["id_token"]))?;
    let existing = a.registration.as_ref().map(|r| r.0.clone());
    let conn = app
        .store
        .run(move |db| {
            let tx =
                rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
            let email = claims["email"].as_str();
            let known = tx
                .query_row(
                    "SELECT id FROM provider_connections WHERE provider='chatgpt' AND json_valid(provider_specific_data) AND json_extract(provider_specific_data,'$.issuer')=? AND json_extract(provider_specific_data,'$.subject')=? AND json_extract(provider_specific_data,'$.clientId')=?",
                    params![ISSUER, string(&data["subject"]), string(&data["clientId"])],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            if let Some(existing) = existing {
                ensure!(known.as_ref() == Some(&existing))
            }
            let conn = known.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let changed = tx.execute(
                "INSERT INTO provider_connections(id,provider,auth_type,name,email,access_token,refresh_token,id_token,expires_at,token_expires_at,provider_specific_data,is_active,test_status,last_error,created_at,updated_at)
 VALUES(?1,'chatgpt','oauth',?2,?3,?4,?5,?6,?7,?7,?8,?9,?10,?11,?12,?12)
 ON CONFLICT(id) DO UPDATE SET email=coalesce(?3,email),access_token=?4,refresh_token=?5,id_token=?6,expires_at=?7,token_expires_at=?7,provider_specific_data=json_patch(provider_specific_data,?8),is_active=?9,test_status=?10,last_error=?11,updated_at=?12,error_code=NULL,last_error_type=NULL,rate_limited_until=NULL,backoff_level=0 WHERE provider='chatgpt'",
                params![
                    conn,
                    email.unwrap_or("ChatGPT"),
                    email,
                    access,
                    refresh,
                    identity,
                    expiry,
                    data.to_string(),
                    allowed,
                    if allowed { "active" } else { "unavailable" },
                    (!allowed).then_some(
                        "ChatGPT plan usage was not authorized. Sign in again to enable it."
                    ),
                    now.to_rfc3339()
                ],
            )?;
            ensure!(changed == 1);
            tx.commit()?;
            Ok(conn)
        })
        .await?;
    if !allowed {
        return Ok((
            false,
            Some(
                "Signed in without plan usage. Sign in again and allow ChatGPT plan usage to enable models.",
            ),
        ));
    }
    let discovery = async {
        let (status, payload) = fetch(
            http.get(url(&format!("{RESOURCE}/models"), fixture))
                .bearer_auth(string(&t["access_token"])),
        )
        .await?;
        ensure!(status.is_success() && payload["models"].is_array());
        let mut models = vec![];
        for item in arr(&payload["models"]) {
            ensure!(nonempty(&item["slug"]) && item["visibility"].is_string());
            if item["visibility"] == "list" {
                models.push(json!({
                    "id": item["slug"],
                    "name": item["display_name"].as_str().unwrap_or(string(&item["slug"])),
                    "owned_by": "chatgpt",
                    "apiFormat": "responses",
                    "supportedEndpoints": ["chat"]
                }));
            }
        }
        app.store
            .run(move |db| {
                panel::put(
                    db,
                    "syncedAvailableModels",
                    &format!("chatgpt:{conn}"),
                    &json!(models),
                )
            })
            .await
    }
    .await;
    Ok((
        true,
        discovery.is_err().then_some(
            "Signed in, but the live model catalog could not be loaded. Use Sync models to retry.",
        ),
    ))
}
