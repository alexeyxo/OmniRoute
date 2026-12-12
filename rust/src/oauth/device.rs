// Device grants are initiated here and bound to both the provider and a
// per-attempt verifier. No caller-selected token or verification endpoints.
use super::*;
use std::{collections::HashMap, time::Instant};
struct Session {
    expires: Instant,
    poll_at: Instant,
    delay: Duration,
}
#[derive(Default)]
pub(crate) struct Devices(Mutex<HashMap<[u8; 32], Session>>);
fn key(c: &Client, code: &str, verifier: &str) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(&(&c.name, &c.id, code, verifier)).unwrap()).into()
}
pub(super) fn headers(
    req: reqwest::RequestBuilder,
    provider: &str,
    machine: &str,
) -> reqwest::RequestBuilder {
    if provider != "kimi-coding" {
        return req;
    }
    req.header("x-msh-platform", "omniroute")
        .header("x-msh-version", env!("CARGO_PKG_VERSION"))
        .header("x-msh-device-name", "OmniRoute")
        .header(
            "x-msh-device-model",
            format!("{} {}", env::consts::OS, env::consts::ARCH),
        )
        .header(
            "x-msh-device-id",
            uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_URL,
                format!("omniroute:kimi:{machine}").as_bytes(),
            )
            .to_string(),
        )
}
fn check_url(provider: &str, value: &Value) -> bool {
    let Some(url) = value.as_str().and_then(|s| reqwest::Url::parse(s).ok()) else {
        return false;
    };
    let domain = if provider == "qwen" {
        "qwen.ai"
    } else {
        "kimi.com"
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .is_some_and(|h| h == domain || h.ends_with(&format!(".{domain}")))
}
fn state(code: &str) -> Response {
    Json(json!({"success":false,"error":code,"pending":matches!(code,"authorization_pending"|"slow_down")})).into_response()
}
impl Devices {
    async fn begin(&self, c: &Client, data: Value, verifier: String) -> Response {
        let (Some(code), Some(user)) = (
            data["device_code"].as_str().filter(|v| !v.is_empty()),
            data["user_code"].as_str().filter(|v| !v.is_empty()),
        ) else {
            return error(StatusCode::BAD_GATEWAY, "Invalid device code response");
        };
        let uri = if c.name == "kimi-coding" && data["verification_uri"].is_null() {
            json!("https://auth.kimi.com/activate")
        } else {
            data["verification_uri"].clone()
        };
        if !check_url(&c.name, &uri) {
            return error(
                StatusCode::BAD_GATEWAY,
                "Invalid device verification address",
            );
        }
        let seconds = data["expires_in"].as_u64().unwrap_or(600).clamp(1, 3600);
        let interval = data["interval"].as_u64().unwrap_or(5).clamp(1, 60);
        let delay = Duration::from_secs(interval);
        let now = Instant::now();
        let mut sessions = self.0.lock().await;
        sessions.retain(|_, s| s.expires > now);
        if sessions.len() >= 128 {
            return error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many pending device logins",
            );
        }
        sessions.insert(
            key(c, code, &verifier),
            Session {
                expires: now + Duration::from_secs(seconds),
                poll_at: now + delay,
                delay,
            },
        );
        let mut result = json!({"device_code":code,"user_code":user,"codeVerifier":verifier,"verification_uri":uri,"interval":interval,"expires_in":seconds});
        if check_url(&c.name, &data["verification_uri_complete"]) {
            result["verification_uri_complete"] = data["verification_uri_complete"].clone()
        }
        Json(result).into_response()
    }
    async fn poll(
        &self,
        c: &Client,
        post: reqwest::RequestBuilder,
        input: &Value,
    ) -> std::result::Result<Value, Response> {
        let (Some(code), Some(verifier)) =
            (input["deviceCode"].as_str(), input["codeVerifier"].as_str())
        else {
            return Err(bad("Missing device code or verifier"));
        };
        let id = key(c, code, verifier);
        let mut session = {
            let mut pending = self.0.lock().await;
            let Some(current) = pending.get(&id) else {
                return Err(state("expired_token"));
            };
            let now = Instant::now();
            if current.expires <= now {
                pending.remove(&id);
                return Err(state("expired_token"));
            }
            if current.poll_at > now {
                return Err(state("authorization_pending"));
            }
            pending.remove(&id).unwrap()
        };
        let mut form = json!({"client_id":c.id,"device_code":code,"grant_type":"urn:ietf:params:oauth:grant-type:device_code"});
        if c.name == "qwen" {
            form["code_verifier"] = verifier.into()
        }
        let (ok, data) = match post.form(&form).send().await {
            Ok(r) => (
                r.status().is_success(),
                r.json::<Value>().await.unwrap_or_default(),
            ),
            Err(_) => (false, Value::Null),
        };
        if session.expires <= Instant::now() {
            return Err(state("expired_token"));
        }
        if ok && data["access_token"].is_string() {
            return Ok(data);
        }
        let problem = match data["error"].as_str() {
            Some("expired_token") => return Err(state("expired_token")),
            Some("authorization_pending") => "authorization_pending",
            Some("slow_down") | None => {
                session.delay =
                    (session.delay + Duration::from_secs(5)).min(Duration::from_secs(60));
                "slow_down"
            }
            _ => return Err(state("access_denied")),
        };
        session.poll_at = Instant::now() + session.delay;
        self.0.lock().await.insert(id, session);
        Err(state(problem))
    }
}
pub(super) async fn flow(
    app: App,
    c: Client,
    action: &str,
    method: Method,
    body: axum::body::Bytes,
) -> Response {
    let server = app.server.as_ref().unwrap();
    let post = |url| {
        headers(app.client.post(url), &c.name, &server.machine)
            .header("accept", "application/json")
            .timeout(Duration::from_secs(20))
    };
    if method == Method::GET && action == "device-code" {
        let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 48]>());
        let mut form = json!({"client_id":c.id});
        if c.name == "qwen" {
            form["scope"] = json!(c.scope);
            form["code_challenge"] = json!(URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier)));
            form["code_challenge_method"] = json!("S256");
        }
        if let Ok(r) = post(c.auth).form(&form).send().await
            && r.status().is_success()
            && let Ok(data) = r.json::<Value>().await
        {
            return server.devices.begin(&c, data, verifier).await;
        }
        return error(StatusCode::BAD_GATEWAY, "Device authorization unavailable");
    }
    if method != Method::POST || action != "poll" {
        return bad("Use device-code and poll");
    }
    let data = serde_json::from_slice(&body).unwrap_or_default();
    let grant = match server.devices.poll(&c, post(c.token), &data).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let secret = app.shared.clone().unwrap();
    app.store
        .run(move |db| save_grant(db, &secret, &c.name, None, &grant, None))
        .await
        .unwrap_or_else(internal)
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Form, body::to_bytes};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn read(r: Response) -> Value {
        serde_json::from_slice(&to_bytes(r.into_body(), 8192).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn device_poll_pending_slowdown_and_single_use() -> Result<()> {
        for name in ["qwen", "kimi-coding"] {
            let client = Client {
                name: name.into(),
                id: "test".into(),
                auth: "",
                token: "",
                redirect: String::new(),
                scope: "",
            };
            let pending = Devices::default();
            let requests = Arc::new(AtomicUsize::new(0));
            let counter = requests.clone();
            let router = Router::new().route(
                "/token",
                post(move |Form(form): Form<BTreeMap<String, String>>| {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    async move {
                        assert_eq!(form.contains_key("code_verifier"), name == "qwen");
                        assert_eq!(form["device_code"], "device");
                        assert_eq!(form["client_id"], "test");
                        match n {
                            0 => (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"error":"authorization_pending"})),
                            ),
                            1 => (StatusCode::BAD_REQUEST, Json(json!({"error":"slow_down"}))),
                            _ => (StatusCode::OK, Json(json!({"access_token":"fixture"}))),
                        }
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/token", listener.local_addr()?);
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let req = || reqwest::Client::new().post(&url);
            let mut data = json!({"device_code":"device","user_code":"abc","verification_uri":"https://unrelated.invalid","access_token":"never-return"});
            assert_eq!(
                pending
                    .begin(&client, data.clone(), "proof".into())
                    .await
                    .status(),
                502
            );
            data["verification_uri"] = if name == "qwen" {
                json!("https://chat.qwen.ai/activate")
            } else {
                Value::Null
            };
            let issued = read(pending.begin(&client, data, "proof".into()).await).await;
            assert!(issued.get("access_token").is_none());
            assert_eq!(issued["interval"], 5);
            let body = json!({"deviceCode":"device","codeVerifier":"proof"});
            assert_eq!(
                read(pending.poll(&client, req(), &body).await.unwrap_err()).await["pending"],
                true
            );
            let wrong = json!({"deviceCode":"device","codeVerifier":"invalid"});
            assert_eq!(
                read(pending.poll(&client, req(), &wrong).await.unwrap_err()).await["error"],
                "expired_token"
            );
            assert_eq!(requests.load(Ordering::SeqCst), 0);
            let id = key(&client, "device", "proof");
            for expected in ["authorization_pending", "slow_down", "ok"] {
                pending.0.lock().await.get_mut(&id).unwrap().poll_at = Instant::now();
                let result = pending.poll(&client, req(), &body).await;
                if expected == "ok" {
                    assert_eq!(result.unwrap()["access_token"], "fixture");
                } else {
                    assert_eq!(read(result.unwrap_err()).await["error"], expected);
                    if expected == "slow_down" {
                        assert_eq!(pending.0.lock().await[&id].delay.as_secs(), 10);
                    }
                }
            }
            assert_eq!(
                read(pending.poll(&client, req(), &body).await.unwrap_err()).await["error"],
                "expired_token"
            );
            assert_eq!(requests.load(Ordering::SeqCst), 3);
            task.abort();
        }
        Ok(())
    }
}
