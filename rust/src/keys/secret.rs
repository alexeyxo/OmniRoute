// Store a recoverable encrypted value separately from the authentication index.
use super::*;
use axum::{
    extract::Path,
    http::{HeaderMap, header},
};
use sha2::{Digest, Sha256};

pub(crate) fn fingerprint(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

pub(super) struct Issued {
    pub(super) token: String,
    pub(super) encrypted: String,
    pub(super) hash: String,
    pub(super) prefix: String,
}

impl Issued {
    pub(super) fn new(machine: &str, secrets: &Secrets) -> Result<Self> {
        let token = if let Ok(secret) = env::var("API_KEY_SECRET")
            && !secret.trim().is_empty()
        {
            // Match generateApiKeyWithMachine for deployments sharing a secret with TypeScript.
            let key_id = hex::encode(rand::random::<[u8; 3]>());
            let mut crc = [0; 4];
            pbkdf2::pbkdf2_hmac::<Sha256>(
                format!("{machine}{key_id}").as_bytes(),
                secret.as_bytes(),
                1000,
                &mut crc,
            );
            format!("sk-{machine}-{key_id}-{}", hex::encode(crc))
        } else {
            format!("sk-{}", hex::encode(rand::random::<[u8; 32]>()))
        };
        Self::from_token(token, secrets)
    }
    pub(super) fn from_token(token: String, secrets: &Secrets) -> Result<Self> {
        let encrypted = secrets.encode(&token)?;
        anyhow::ensure!(
            encrypted.starts_with("enc:v1:"),
            "API key encryption unavailable"
        );
        Ok(Self {
            prefix: token.chars().take(12).collect(),
            hash: fingerprint(&token),
            encrypted,
            token,
        })
    }
}

pub(crate) async fn regenerate(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let secrets = app.shared.clone().unwrap();
    app.store
        .run(move |db| rotate(db, &secrets, &id))
        .await
        .unwrap_or_else(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":"Failed to regenerate key"})),
            )
                .into_response()
        })
}

fn rotate(db: &Connection, secrets: &Secrets, id: &str) -> Result<Response> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let existing=tx.query_row(
            "SELECT name,source IS 'system',coalesce(nullif(machine_id,''),'0000000000000000'),key,key_hash FROM api_keys WHERE id=?",
            [id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?))
        ).optional()?;
    let Some((name, system, machine, old, old_hash)) = existing else {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({"error":"Key not found"})),
        )
            .into_response());
    };
    if system {
        let body = json!({"error":{"message":"System API keys cannot be regenerated","type":"permission_error","code":"permission_denied"}});
        return Ok((StatusCode::FORBIDDEN, Json(body)).into_response());
    }
    let issued = Issued::new(&machine, secrets)?;
    anyhow::ensure!(
        old != issued.token && old_hash.as_ref() != Some(&issued.hash),
        "Unchanged key"
    );
    let changed = tx.execute(
        "UPDATE api_keys SET key=?,key_hash=?,key_prefix=? WHERE id=? AND source IS NOT 'system'",
        params![issued.encrypted, issued.hash, issued.prefix, id],
    )?;
    anyhow::ensure!(changed == 1, "Key unavailable");
    tx.execute(
        "INSERT INTO audit_log(action,target,details) VALUES('apiKey.regenerate',?,?)",
        params![id, json!({"name":name}).to_string()],
    )?;
    tx.commit()?;
    let result = json!({"message":"API key regenerated successfully","key":issued.token,"id":id});
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response())
}
