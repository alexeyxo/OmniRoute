use crate::*;
use axum::extract::Path;
use hmac::{Hmac, Mac};
use rusqlite::{OptionalExtension, params};
use std::time::Instant;

const BLOCKED: &str = "Blocked private or local provider URL";
const FAILED: &str = "fetch failed";

fn preview(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut units = text.encode_utf16();
    let prefix: Vec<_> = units.by_ref().take(2048).collect();
    let mut value = String::from_utf16_lossy(&prefix);
    if units.next().is_some() {
        value.push('…');
    }
    value
}

async fn deliver(
    target: &str,
    body: &str,
    timestamp: &str,
    secret: Option<&str>,
    allow_private: bool,
) -> Result<(u16, String), &'static str> {
    let mut url = reqwest::Url::parse(target).map_err(|_| BLOCKED)?;
    let mut redact = false;
    for hop in 0..=3 {
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(BLOCKED);
        }
        let host = url.host_str().ok_or(BLOCKED)?.trim_matches(['[', ']']);
        if matches!(
            host.trim_end_matches('.'),
            "metadata.google.internal" | "metadata.goog"
        ) {
            return Err(BLOCKED);
        }
        let addrs: Vec<_> =
            tokio::net::lookup_host((host, url.port_or_known_default().ok_or(BLOCKED)?))
                .await
                .map_err(|_| "Webhook host could not be resolved (blocked)")?
                .collect();
        if addrs.is_empty() {
            return Err(BLOCKED);
        }
        for addr in &addrs {
            let ip = addr.ip().to_canonical();
            if !provider_http::non_metadata(ip) {
                return Err(BLOCKED);
            }
            if !favicon::public(ip) {
                if !allow_private {
                    return Err(BLOCKED);
                }
                redact = true;
            }
        }
        // Keep the original hostname for TLS while connecting only to the checked answers.
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, &addrs)
            .build()
            .map_err(|_| FAILED)?;
        let mut req = client
            .post(url.clone())
            .header("User-Agent", "OmniRoute-Webhook/1.0")
            .header("content-type", "application/json");
        if let Some(secret) = secret.filter(|s| !s.is_empty()) {
            let mut mac =
                Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| FAILED)?;
            mac.update(body.as_bytes());
            req = req
                .header(
                    "X-Webhook-Signature",
                    format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
                )
                .header("X-Webhook-Event", "test.ping")
                .header("X-Webhook-Timestamp", timestamp);
        }
        let mut response = req.body(body.to_owned()).send().await.map_err(|_| FAILED)?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("Webhook redirect missing Location header")?;
            if hop == 3 {
                return Err("Webhook exceeded 3 redirect limit");
            }
            url = url.join(location).map_err(|_| BLOCKED)?;
            continue;
        }
        let code = response.status().as_u16();
        if redact {
            return Ok((code, "<redacted: private target>".into()));
        }
        let mut bytes = Vec::new();
        while let Ok(Some(part)) = response.chunk().await {
            let remaining = 8196 - bytes.len();
            bytes.extend_from_slice(&part[..remaining.min(part.len())]);
            if bytes.len() == 8196 {
                break;
            }
        }
        return Ok((code, preview(&bytes)));
    }
    Err(FAILED)
}

pub(super) async fn test(State(app): State<App>, Path(id): Path<String>) -> Response {
    let key = id.clone();
    let (url, secret, allow_private) = match app
        .store
        .run(move |db| {
            let allow = flags::disabled_by_default(db, "OMNIROUTE_ALLOW_PRIVATE_PROVIDER_URLS")?;
            Ok(db
                .query_row("SELECT url,secret FROM webhooks WHERE id=?", [key], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        allow,
                    ))
                })
                .optional()?)
        })
        .await
    {
        Ok(Some(v)) => v,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error":"Webhook not found"})),
            )
                .into_response();
        }
        Err(e) => return internal(e),
    };
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let payload = json!({"event":"test.ping","timestamp":timestamp,"data":{"message":"Test webhook delivery from OmniRoute","webhookId":id}});
    let body = payload.to_string();
    let start = Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        deliver(&url, &body, &timestamp, secret.as_deref(), allow_private),
    )
    .await
    .unwrap_or(Err("This operation was aborted"));
    let latency = start.elapsed().as_millis() as i64;
    let (status, reply, err) = match outcome {
        Ok((code, text)) => (code, text, None),
        Err(e) => (0, String::new(), Some(e)),
    };
    let success = (200..300).contains(&status);
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        tx.execute("UPDATE webhooks SET last_triggered_at=datetime('now'),last_status=?,failure_count=CASE WHEN ? THEN 0 ELSE failure_count+1 END WHERE id=?",params![status,success,id])?;
        tx.execute("INSERT INTO webhook_deliveries(webhook_id,event_type,status,http_status,latency_ms,error,payload_snapshot)
              VALUES(?,'test.ping',?,?,?,?,?)",params![id,if success{"success"}else{"failed"},(status!=0).then_some(status),latency,err,body.chars().take(2000).collect::<String>()])?;
        tx.execute("DELETE FROM webhook_deliveries WHERE webhook_id=?1 AND id NOT IN (SELECT id FROM webhook_deliveries WHERE webhook_id=?1 ORDER BY id DESC LIMIT 100)",[id])?;
        tx.commit()?;
        Ok(Json(json!({"delivered":success,"status":status,"latencyMs":latency,"payloadSent":payload,"responseBody":reply,"error":err})).into_response())
    }).await.unwrap_or_else(internal)
}

#[test]
fn bounded_preview() {
    assert_eq!(preview("😃".repeat(1024).as_bytes()), "😃".repeat(1024));
    assert_eq!(
        preview("界".repeat(2049).as_bytes()),
        "界".repeat(2048) + "…"
    );
}
