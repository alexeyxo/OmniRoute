//! Telegram Mini App and Bot API webhook. Never trust a webhook chat id
//! before authenticating the delivery and checking the sender separately.
use super::*;
use axum::body::{Body, Bytes};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::sync::{LazyLock, Mutex};
type Mac256 = Hmac<Sha256>;
static SEEN: LazyLock<Mutex<BTreeMap<String, i64>>> = LazyLock::new(Default::default);
pub(super) fn routes() -> Router<App> {
    Router::new().route("/api/telegram/update", post(update))
}
fn reject(code: u16, msg: &str) -> Response {
    (
        StatusCode::from_u16(code).unwrap(),
        Json(json!({"ok":false,"error":msg})),
    )
        .into_response()
}
fn valid_token(v: &str) -> bool {
    v.split_once(':').is_some_and(|(n, s)| {
        !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
            && s.len() >= 35
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}
fn allowed(id: i64) -> bool {
    if !env::var("TELEGRAM_USER_ALLOWLIST_ENABLED").is_ok_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        )
    }) {
        return true;
    }
    id > 0
        && env::var("TELEGRAM_ALLOWED_USER_IDS")
            .is_ok_and(|s| s.split(',').any(|x| x.trim() == id.to_string()))
}
fn verify(data: &str, token: &str, message: &str) -> Option<i64> {
    let mut values = BTreeMap::new();
    // Telegram's signed data uses decodeURIComponent, which preserves literal '+'.
    for (k, v) in url::form_urlencoded::parse(data.replace('+', "%2B").as_bytes()) {
        if values.insert(k.into_owned(), v.into_owned()).is_some() {
            return None;
        }
    }
    let hash = values.remove("hash")?;
    let now = chrono::Utc::now().timestamp();
    let at = values.get("auth_date")?.parse::<i64>().ok()?;
    if now.abs_diff(at) > 86400 {
        return None;
    }
    let signed = values
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut mac = Mac256::new_from_slice(b"WebAppData").ok()?;
    mac.update(token.as_bytes());
    let mut mac = Mac256::new_from_slice(&mac.finalize().into_bytes()).ok()?;
    mac.update(signed.as_bytes());
    mac.verify_slice(&hex::decode(&hash).ok()?).ok()?;
    if env::var("TELEGRAM_INITDATA_ANTI_REPLAY").as_deref() == Ok("true") {
        let key = format!(
            "{}:{}",
            hash.to_ascii_lowercase(),
            keys::secret::fingerprint(message)
        );
        let mut seen = SEEN.lock().ok()?;
        seen.retain(|_, until| *until >= now);
        if seen.contains_key(&key) {
            return None;
        }
        if seen.len() >= 10_000 {
            let k = seen.iter().min_by_key(|(_, t)| **t)?.0.clone();
            seen.remove(&k);
        }
        seen.insert(key, at + 86400);
    }
    Some(
        values
            .get("user")
            .and_then(|v| serde_json::from_str::<Value>(v).ok())
            .and_then(|v| v["id"].as_i64())
            .filter(|id| *id > 0)
            .unwrap_or_default(),
    )
}
async fn chat(app: App, user: i64, text: &str) -> Result<String> {
    if text.trim().is_empty() {
        return Ok(String::new());
    }
    let machine = app.server.as_ref().unwrap().machine.clone();
    let secrets = app.shared.clone().unwrap();
    let auth = app
        .store
        .run(move |db| keys::telegram(db, &secrets, &machine, user))
        .await?;
    let response = match auth {
        Ok(policy) if !policy.exclusive => {
            let model = env::var("TELEGRAM_DEFAULT_MODEL")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or("auto/chat".into());
            let body = json!({"model":model,"stream":false,"messages":[{"role":"user","content":text.trim()}]});
            let request = Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .extension(policy)
                .body(Body::from(body.to_string()))?;
            proxy::forward(State(app), request).await
        }
        Ok(_) => return Ok("⚠️ Exclusive lease required".into()),
        Err(r) => r,
    };
    let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024).await?;
    let v: Value = serde_json::from_slice(&bytes)?;
    if let Some(msg) = v["error"]["message"].as_str() {
        return Ok(format!("⚠️ {msg}"));
    }
    let c = &v["choices"][0];
    Ok(c["message"]["content"]
        .as_str()
        .or_else(|| c["text"].as_str())
        .unwrap_or_default()
        .to_owned())
}
async fn deliver(app: App, fixture: Fixture, token: String, id: i64, message: Value) -> Result<()> {
    let text = string(&message["text"]);
    let mut body = json!({"chat_id":id});
    if matches!(text, "/start" | "/start@") {
        body["text"] = json!(
            "👋 Welcome! This bot bridges Telegram and your OmniRoute gateway.\n\n• Send any message and I'll route it through your configured models.\n• Open the Mini App for a full chat UI.\n\n🚀 Open the Mini App: https://t.me/YOUR_BOT?startapp=miniapp"
        );
        body["parse_mode"] = json!("Markdown");
    } else {
        if let Some(mid) = message["message_id"].as_i64() {
            body["reply_to_message_id"] = json!(mid)
        }
        if text.starts_with('/') {
            body["text"] = json!("Unsupported command. Try /start or just send a message.");
        } else {
            let mut answer = chat(app, id, text).await.unwrap_or_default();
            if answer.is_empty() {
                answer = "⚠️ The gateway returned an empty response.".into()
            }
            if answer.encode_utf16().count() > 4096 {
                let mut left = 4090usize;
                answer = answer
                    .chars()
                    .take_while(|c| {
                        if let Some(next) = left.checked_sub(c.len_utf16()) {
                            left = next;
                            true
                        } else {
                            false
                        }
                    })
                    .collect();
                answer.push('…')
            }
            body["text"] = json!(answer);
            body["parse_mode"] = json!("Markdown");
        }
    }
    let base =
        env::var("TELEGRAM_BOT_API_BASE").unwrap_or_else(|_| "https://api.telegram.org".into());
    let endpoint = format!("{}/bot{token}/sendMessage", base.trim_end_matches('/'));
    let _ = fetch(client()?.post(url(&endpoint, &fixture)).json(&body)).await?;
    Ok(())
}
async fn update(State(app): State<App>, fixture: Fixture, h: HeaderMap, b: Bytes) -> Response {
    let token = env::var("TELEGRAM_BOT_TOKEN").unwrap_or_default();
    if !valid_token(&token) {
        return reject(503, "Telegram not configured");
    }
    let Ok(v) = serde_json::from_slice::<Value>(&b) else {
        return reject(400, "Invalid JSON");
    };
    if !v.is_object()
        || v.get("message")
            .is_some_and(|m| !m.is_object() && !m.is_string())
        || v.get("initData").is_some_and(|s| !s.is_string())
        || v.get("update_id").is_some_and(|s| !s.is_number())
    {
        return reject(400, "Invalid request");
    }
    let m = &v["message"];
    if let Some(data) = v["initData"].as_str().filter(|s| !s.is_empty()) {
        let Some(message) = m.as_str().filter(|s| !s.trim().is_empty()) else {
            return reject(400, "message is required");
        };
        let Some(user) = verify(data, &token, message) else {
            return reject(401, "Invalid initData signature");
        };
        if !allowed(user) {
            return reject(403, "Telegram user not allowed");
        }
        let mut answer = chat(app, user, message).await.unwrap_or_default();
        if answer.is_empty() {
            answer = "⚠️ Empty gateway response.".into()
        }
        return Json(json!({"ok":true,"reply":answer})).into_response();
    }
    let secret = env::var("TELEGRAM_WEBHOOK_SECRET").unwrap_or_default();
    if secret.is_empty() {
        return reject(503, "Telegram webhook secret not configured");
    }
    if !h
        .get("x-telegram-bot-api-secret-token")
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(secret.as_bytes())))
    {
        return reject(401, "Unauthorized");
    }
    if let Some(id) = m["chat"]["id"].as_i64()
        && m["text"].is_string()
        && allowed(m["from"]["id"].as_i64().unwrap_or_default())
    {
        tokio::spawn(deliver(app, fixture, token, id, m.clone()));
    }
    Json(json!({"ok":true})).into_response()
}
