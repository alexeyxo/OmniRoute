//! Dashboard OIDC authorization-code flow and the public Entra discovery document.
use super::*;
use axum::{extract::RawQuery, response::Redirect};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use reqwest::{Client, Url};
use sha2::{Digest, Sha256};
use uuid::Uuid;
mod groups;
pub(crate) use groups::validate_groups;
mod policy;
mod token;
pub(crate) use policy::policy;

fn field<'a>(settings: &'a Settings, name: &str) -> &'a str {
    settings
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
}
fn endpoint(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    (url.username().is_empty()
        && url.password().is_none()
        && url.host().is_some()
        && (url.scheme() == "https" || local && url.scheme() == "http"))
        .then_some(url)
}

pub(super) async fn sso(State(app): State<App>) -> Response {
    let result=app.store.run(|db|{
        let settings=dashboard::values(db,"settings")?;
        let tenant=field(&settings,"entraTenantId");
        let audience=field(&settings,"entraApiAudience");
        if settings.get("entraSsoEnabled")!=Some(&Value::Bool(true))||tenant.is_empty()||audience.is_empty(){
            return Ok(json!({"enabled":false}));
        }
        let candidate=field(&settings,"entraAuthorityHost").trim_end_matches('/');
        let authority=if endpoint(candidate).is_some_and(|u|u.query().is_none() && u.fragment().is_none()){candidate}else{"https://login.microsoftonline.com"};
        Ok(json!({"enabled":true,"authorityHost":authority,"tenantId":tenant,"clientId":field(&settings,"entraClientId"),
            "audience":audience,"issuer":format!("{authority}/{tenant}/v2.0"),"scope":format!("{audience}/.default")}))
    }).await;
    Json(result.unwrap_or_else(|_| json!({"enabled":false}))).into_response()
}

struct Provider {
    issuer: String,
    client_id: String,
    secret: String,
    redirect_uri: String,
    settings: Settings,
    http: Client,
    metadata: Value,
}
impl Provider {
    async fn load(app: &App, origin: &str) -> Option<Self> {
        let settings = app
            .store
            .run(|db| dashboard::values(db, "settings"))
            .await
            .ok()?;
        let issuer = field(&settings, "oidcIssuer")
            .trim_end_matches('/')
            .to_owned();
        let client_id = field(&settings, "oidcClientId").to_owned();
        let secret = app
            .shared
            .as_ref()?
            .decode(field(&settings, "oidcClientSecret").to_owned())
            .ok()?
            .trim()
            .to_string();
        if settings.get("oidcEnabled") != Some(&Value::Bool(true))
            || client_id.is_empty()
            || secret.is_empty()
        {
            return None;
        }
        endpoint(&issuer)?;
        let path = field(&settings, "oidcRedirectPath");
        let path = if path.is_empty() {
            "/api/auth/oidc/callback"
        } else {
            path
        };
        if !path.starts_with('/') || path.starts_with("//") {
            return None;
        }
        let redirect_uri = format!("{origin}{path}");
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .ok()?;
        Some(Self {
            issuer,
            client_id,
            secret,
            redirect_uri,
            settings,
            http,
            metadata: Value::Null,
        })
    }
    async fn discover(&mut self) {
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        if let Ok(response) = self.http.get(url).send().await
            && response.status().is_success()
        {
            self.metadata = response.json().await.unwrap_or_default();
        }
    }
    fn endpoint(&self, key: &str, path: &str) -> Option<Url> {
        match self.metadata[key].as_str().filter(|v| !v.is_empty()) {
            Some(url) => endpoint(url),
            None => endpoint(&format!("{}/{}", self.issuer, path)),
        }
    }
}
fn origin(headers: &HeaderMap) -> Option<String> {
    let proto = if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"))
    {
        "https"
    } else {
        "http"
    };
    let host = headers
        .get(header::HOST)?
        .to_str()
        .ok()?
        .parse::<axum::http::uri::Authority>()
        .ok()?;
    if !matches!(host.host(), "localhost" | "127.0.0.1" | "[::1]") || host.as_str().contains('@') {
        return None;
    }
    Some(format!("{proto}://{host}"))
}
fn flow_cookie(response: &mut Response, name: &str, value: &str, tls: bool) {
    let ttl = if value.is_empty() { 0 } else { 600 };
    let flags = if tls { "; Secure" } else { "" };
    let cookie = format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={ttl}{flags}");
    response
        .headers_mut()
        .append(SET_COOKIE, cookie.parse().unwrap());
}
pub(super) async fn login(State(app): State<App>, headers: HeaderMap) -> Response {
    let Some(origin) = origin(&headers) else {
        return bad("Invalid host");
    };
    let unconfigured = || {
        (StatusCode::BAD_REQUEST,Json(json!({"error":"OIDC is not configured. Use password login or configure OIDC in settings."}))).into_response()
    };
    let Some(mut provider) = Provider::load(&app, &origin).await else {
        return unconfigured();
    };
    provider.discover().await;
    let Some(mut url) = provider.endpoint("authorization_endpoint", "authorize") else {
        return unconfigured();
    };
    let scope = provider
        .settings
        .get("oidcScopes")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|v| {
            v.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_else(|| "openid profile email".into());
    let state = Uuid::new_v4().to_string();
    let nonce = Uuid::new_v4().to_string();
    let verifier = B64.encode(rand::random::<[u8; 32]>());
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    let params = [
        ("response_type", "code"),
        ("client_id", &provider.client_id),
        ("redirect_uri", &provider.redirect_uri),
        ("scope", &scope),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("nonce", &nonce),
    ];
    let existing: Vec<_> = url
        .query_pairs()
        .filter(|(k, _)| !params.iter().any(|(p, _)| k == p))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(existing)
        .extend_pairs(params);
    let mut res = Redirect::temporary(url.as_str()).into_response();
    for (name, value) in [
        ("oidc_state", state),
        ("oidc_pkce_verifier", verifier),
        ("oidc_nonce", nonce),
    ] {
        flow_cookie(&mut res, name, &value, sessions::secure(&headers));
    }
    res
}

pub(super) async fn callback(
    State(app): State<App>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(origin) = origin(&headers) else {
        return bad("Invalid host");
    };
    let denied = |reason: &str| {
        Redirect::temporary(&format!("{origin}/login?oidc_error={reason}")).into_response()
    };
    let query = query.unwrap_or_default();
    let param = |key: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default()
    };
    let code = param("code");
    let state = param("state");
    if code.is_empty() || state.is_empty() {
        return denied("missing_code");
    }
    if !sessions::cookie_value(&headers, "oidc_state")
        .is_some_and(|v| bool::from(v.as_bytes().ct_eq(state.as_bytes())))
    {
        return denied("invalid_state");
    }
    let tls = sessions::secure(&headers);
    let mut response = match finish(&app, &headers, &origin, &code).await {
        Err(reason) => denied(reason),
        Ok(jwt) => {
            let mut r = Redirect::temporary(&format!("{origin}/dashboard")).into_response();
            r.headers_mut()
                .append(SET_COOKIE, session_header(&jwt, tls));
            flow_cookie(&mut r, "oidc_pkce_verifier", "", tls);
            flow_cookie(&mut r, "oidc_nonce", "", tls);
            r
        }
    };
    flow_cookie(&mut response, "oidc_state", "", tls);
    response
}
async fn finish(
    app: &App,
    headers: &HeaderMap,
    origin: &str,
    code: &str,
) -> Result<String, &'static str> {
    let mut provider = Provider::load(app, origin).await.ok_or("not_configured")?;
    let allowed = policy(&provider.settings).map_err(|_| "not_configured")?;
    provider.discover().await;
    let token = provider
        .exchange(code, sessions::cookie_value(headers, "oidc_pkce_verifier"))
        .await?;
    let claims = provider.verify(&token).await.ok_or("id_token_invalid")?;
    let expected = sessions::cookie_value(headers, "oidc_nonce").ok_or("id_token_invalid")?;
    if !claims["nonce"]
        .as_str()
        .is_some_and(|n| bool::from(n.as_bytes().ct_eq(expected.as_bytes())))
    {
        return Err("id_token_invalid");
    }
    allowed.admit(&claims)?;
    // The provider or admission policy might have changed while waiting on the IdP.
    let snapshot = provider.settings;
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let current = dashboard::values(&tx, "settings")?;
            for key in snapshot
                .keys()
                .chain(current.keys())
                .filter(|k| k.starts_with("oidc"))
            {
                ensure!(snapshot.get(key) == current.get(key), "OIDC policy changed");
            }
            if current.get("setupComplete") != Some(&Value::Bool(true)) {
                native::put(&tx, "settings", "setupComplete", &json!(true))?;
                let revision = current
                    .get("_settingsRevision")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                native::put(
                    &tx,
                    "settings",
                    "_settingsRevision",
                    &json!(revision.saturating_add(1)),
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|_| "server_misconfigured")?;
    sessions::token(app, None).map_err(|_| "server_misconfigured")
}
