//! The owner is an opaque fencing identity. Only its digest is persisted.
use super::*;
use axum::{body::Bytes, http::HeaderMap};
use chrono::{SecondsFormat, Utc};
const MAX_GENERATION: i64 = 9_007_199_254_740_991;
fn response(code: u16, v: Value) -> Response {
    (StatusCode::from_u16(code).unwrap(), CORS, Json(v)).into_response()
}
fn failure(status: u16, code: &str, message: &str) -> Response {
    response(
        status,
        json!({"error":{"type":"lease_error","code":code,"message":message}}),
    )
}
fn stale() -> Response {
    failure(409, "LEASE_FENCE_STALE", "The lease generation is stale")
}
fn unavailable() -> Response {
    failure(
        503,
        "LEASE_SERVICE_UNAVAILABLE",
        "Lease service unavailable",
    )
}
fn owner(h: &HeaderMap, p: &keys::Policy) -> std::result::Result<String, Response> {
    if !p.exclusive {
        return Err(failure(
            403,
            "LEASE_SCOPE_REQUIRED",
            "The lease:exclusive scope is required",
        ));
    }
    if p.connections.is_empty() {
        return Err(failure(
            403,
            "LEASE_KEY_CONFIGURATION_INVALID",
            "Exclusive lease keys require explicit allowed connections",
        ));
    }
    let raw = h
        .get("x-omniroute-lease-owner")
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default()
        .trim();
    if raw.is_empty() {
        return Err(failure(
            400,
            "LEASE_CONTEXT_REQUIRED",
            "Explicit lease owner required",
        ));
    }
    if raw.len() != 47
        || !raw.starts_with("vlo_")
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(failure(
            400,
            "LEASE_CONTEXT_INVALID",
            "Malformed lease owner",
        ));
    }
    Ok(keys::secret::fingerprint(raw))
}

pub(super) async fn authorize(
    app: App,
    mut req: Request,
    client: Option<std::net::IpAddr>,
    next: Next,
) -> Response {
    let h = req.headers();
    let Some(key) = h
        .get(header::AUTHORIZATION)
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .or_else(|| h.get("x-api-key")?.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return failure(
            401,
            "LEASE_AUTHENTICATION_REQUIRED",
            "Authentication required",
        );
    };
    let auth = app
        .store
        .run(move |db| {
            keys::authorize_client(
                db,
                key,
                None,
                true,
                false,
                (client, "/api/v1/session-leases"),
            )
        })
        .await;
    match auth {
        Ok(Ok(policy)) => {
            if let Some(denied) = &policy.budget_denial {
                return denied.response(false);
            }
            req.extensions_mut().insert(policy);
            next.run(req).await
        }
        Ok(Err(r)) if r.status() == StatusCode::UNAUTHORIZED => {
            failure(401, "LEASE_API_KEY_INVALID", "Invalid API key")
        }
        Ok(Err(r)) => r,
        Err(_) => unavailable(),
    }
}

pub(super) async fn pin(
    app: &App,
    h: &HeaderMap,
    policy: &keys::Policy,
) -> std::result::Result<keys::Policy, Response> {
    let hash = owner(h, policy)?;
    let raw = h
        .get("x-omniroute-lease-generation")
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default()
        .trim();
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(failure(
            400,
            "LEASE_CONTEXT_INVALID",
            "Positive lease generation required",
        ));
    }
    let Some(g) = raw.parse::<i64>().ok().filter(|n| *n <= MAX_GENERATION) else {
        return Err(failure(
            400,
            "LEASE_CONTEXT_INVALID",
            "The lease generation header is invalid",
        ));
    };
    let id = policy.id.clone();
    let conn = app
        .store
        .run(move |db| {
            let sql = "SELECT connection_id FROM exclusive_connection_leases
                   WHERE lease_owner_hash=? AND api_key_id=? AND generation=?
                   AND state='ACTIVE' AND julianday(expires_at)>julianday('now')";
            Ok(db
                .query_row(sql, params![hash, id, g], |r| r.get::<_, String>(0))
                .optional()?)
        })
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| failure(409, "LEASE_FENCE_STALE", "LEASE FENCE STALE"))?;
    if !policy.connections.contains(&conn) {
        return Err(failure(
            409,
            "LEASE_CONNECTION_MISMATCH",
            "LEASE CONNECTION MISMATCH",
        ));
    }
    let mut bound = policy.clone();
    bound.connections = vec![conn];
    Ok(bound)
}

pub(super) async fn handle(
    State(app): State<App>,
    axum::Extension(policy): axum::Extension<keys::Policy>,
    h: HeaderMap,
    b: Bytes,
) -> Response {
    if !h
        .get(header::CONTENT_TYPE)
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
    {
        return failure(
            415,
            "LEASE_CONTENT_TYPE_REQUIRED",
            "Content-Type must be application/json",
        );
    }
    let v: Value = serde_json::from_slice(&b).unwrap_or_default();
    let action = v["action"].as_str().unwrap_or_default();
    let model = v["model"].as_str().unwrap_or_default().trim();
    let g = v["generation"].as_i64().unwrap_or_default();
    let valid = match action {
        "acquire" => (1..=512).contains(&model.encode_utf16().count()),
        "renew" | "release" | "status" => {
            (1..=MAX_GENERATION).contains(&g)
                && (action != "release"
                    || v.get("reason")
                        .is_none_or(|r| r == "OWNER_EXIT" || r == "CLIENT_CANCELLED"))
        }
        _ => false,
    };
    if !valid {
        return failure(
            400,
            "LEASE_ACTION_INVALID",
            "Invalid lease lifecycle action",
        );
    }
    let mut candidates = vec![];
    if action == "acquire" {
        let Ok(snapshot) = app.current().await else {
            return unavailable();
        };
        let mapped = snapshot.mapped(model);
        if matches!(mapped.split('/').next(), Some("cgpt-web" | "felo-web")) {
            return failure(
                410,
                "PROVIDER_RETIRED",
                "Provider is retired and unavailable.",
            );
        }
        if !policy.allows(model) || !policy.allows(mapped) {
            return error(StatusCode::FORBIDDEN, "Model not allowed");
        }
        let hash = match owner(&h, &policy) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let Ok(target) = snapshot.routes.target(mapped, None) else {
            return if mapped.contains('/') {
                no_connection()
            } else {
                failure(400, "LEASE_MODEL_INVALID", "The model is unavailable")
            };
        };
        let provider = &snapshot.routes.providers[target.index].id;
        if policy
            .provider
            .as_ref()
            .is_some_and(|required| required != provider)
        {
            return error(StatusCode::FORBIDDEN, "Provider not allowed");
        }
        if policy.token_limits {
            if let Some(denial) = quota::tokens::check(&app, &policy.id, None, model).await {
                return denial;
            }
            if let Some(denial) =
                quota::tokens::check(&app, &policy.id, Some(provider), &target.model).await
            {
                return denial;
            }
        }
        let Some(server) = app.server.as_ref() else {
            return unavailable();
        };
        let locks = server.model_locks.lock().await;
        let mut targets = Vec::new();
        for (index, p) in snapshot.routes.providers.iter().enumerate() {
            if &p.id == provider
                && let Some(id) = &p.connection
                && policy.connections.contains(id)
                && !locks.active(provider, id, &target.model)
                && policy
                    .groups
                    .as_ref()
                    .is_none_or(|group| group.target(&p.id, &p.alias, &target.model))
            {
                targets.push(routing::Target {
                    index,
                    model: target.model.clone(),
                });
            }
        }
        drop(locks);
        if policy.quotas.allocated {
            match quota::filter(&app, &snapshot, policy.id.clone(), &mut targets).await {
                Ok(Some(response)) => return response,
                Ok(None) => (),
                Err(_) => return unavailable(),
            }
        }
        candidates.extend(
            targets
                .into_iter()
                .filter_map(|t| snapshot.routes.providers[t.index].connection.clone()),
        );
        return run(&app, hash, policy.id, v, candidates).await;
    }
    let hash = match owner(&h, &policy) {
        Ok(v) => v,
        Err(r) => return r,
    };
    run(&app, hash, policy.id, v, candidates).await
}
fn no_connection() -> Response {
    failure(
        409,
        "LEASE_NO_ELIGIBLE_CONNECTION",
        "No eligible connection satisfies the managed key policy",
    )
}

async fn run(app: &App, hash: String, key: String, v: Value, candidates: Vec<String>) -> Response {
    app.store
        .run(move |db| {
            let tx =
                rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
            let now = Utc::now();
            let expiry =
                (now + chrono::Duration::seconds(120)).to_rfc3339_opts(SecondsFormat::Millis, true);
            let at = now.to_rfc3339_opts(SecondsFormat::Millis, true);
            let expire = "UPDATE exclusive_connection_leases SET state='EXPIRED',
               ended_at=?1,end_reason='TTL_EXPIRED' WHERE state='ACTIVE' AND expires_at<=?1";
            tx.execute(expire, [&at])?;
            let ctx = Context {
                db: &tx,
                key: &key,
                hash: &hash,
                at: &at,
                expiry: &expiry,
            };
            let answer = ctx.apply(&v, &candidates)?;
            tx.commit()?;
            Ok(answer)
        })
        .await
        .unwrap_or_else(|_| unavailable())
}
struct Context<'a> {
    db: &'a Connection,
    key: &'a str,
    hash: &'a str,
    at: &'a str,
    expiry: &'a str,
}

impl Context<'_> {
    fn apply(&self, v: &Value, candidates: &[String]) -> Result<Response> {
        let Self {
            db,
            key,
            hash,
            at,
            expiry,
        } = *self;
        let action = v["action"].as_str().unwrap();
        let mut g = v["generation"].as_i64().unwrap_or_default();
        if action == "acquire" {
            if candidates.is_empty() {
                return Ok(no_connection());
            }
            let sql = "SELECT api_key_id,connection_id,generation FROM exclusive_connection_leases
                       WHERE lease_owner_hash=? AND state='ACTIVE'";
            let existing = db
                .query_row(sql, [hash], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .optional()?;
            if let Some((owner_key, id, generation)) = existing {
                if owner_key != key || !candidates.contains(&id) {
                    return Ok(failure(
                        409,
                        "LEASE_CONNECTION_MISMATCH",
                        "LEASE CONNECTION MISMATCH",
                    ));
                }
                g = generation;
            } else {
                let mut busy = vec![];
                let mut selected = None;
                for id in candidates {
                    let sql = "SELECT c.provider,l.expires_at FROM provider_connections c
                        LEFT JOIN exclusive_connection_leases l ON l.connection_id=c.id AND l.state='ACTIVE'
                        WHERE c.id=? AND c.is_active=1";
                    let Some((provider, until)) = db
                        .query_row(sql, [id], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                        })
                        .optional()?
                    else {
                        continue;
                    };
                    if let Some(t) = until {
                        busy.push(t);
                        continue;
                    }
                    selected = Some((provider, id));
                    break;
                }
                let Some((provider, id)) = selected else {
                    let Some(first) = busy.iter().min() else {
                        return Ok(no_connection());
                    };
                    let retry = ((chrono::DateTime::parse_from_rfc3339(first)?.timestamp_millis()
                        - Utc::now().timestamp_millis()
                        + 999)
                        / 1000)
                        .clamp(1, 3600);
                    let mut r = response(
                        429,
                        json!({"state":"WAITING_FOR_CAPACITY","error":{"type":"lease_error","code":"LEASE_CAPACITY_UNAVAILABLE","message":"Exclusive managed session capacity is temporarily unavailable"},"reason":"NO_FREE_ELIGIBLE_CONNECTION","retryAfter":retry,"eligibleCount":busy.len(),"freeCount":0}),
                    );
                    r.headers_mut().insert(header::RETRY_AFTER, retry.into());
                    return Ok(r);
                };
                g = db.query_row("SELECT coalesce(max(generation),0)+1 FROM exclusive_connection_leases WHERE lease_owner_hash=?", [hash], |r| r.get(0))?;
                anyhow::ensure!(g <= MAX_GENERATION);
                db.execute("INSERT INTO exclusive_connection_leases(lease_owner_hash,api_key_id,provider,connection_id,generation,state,acquired_at,renewed_at,expires_at) VALUES(?1,?2,?3,?4,?5,'ACTIVE',?6,?6,?7)", params![hash, key, provider, id, g, at, expiry])?;
            }
        }
        if matches!(action, "acquire" | "renew") {
            db.execute("UPDATE exclusive_connection_leases SET renewed_at=?,expires_at=? WHERE lease_owner_hash=? AND api_key_id=? AND generation=? AND state='ACTIVE'", params![at, expiry, hash, key, g])?;
        } else if action == "release" {
            db.execute(
                "UPDATE exclusive_connection_leases SET state='RELEASED',ended_at=?,end_reason=? WHERE lease_owner_hash=? AND api_key_id=? AND generation=? AND state='ACTIVE'",
                params![
                    at,
                    v["reason"].as_str().unwrap_or("OWNER_EXIT"),
                    hash,
                    key,
                    g
                ],
            )?;
        }
        let state = if action == "release" {
            "RELEASED"
        } else {
            "ACTIVE"
        };
        let sql = "SELECT l.acquired_at,l.renewed_at,l.expires_at,c.provider,c.name,c.auth_type,c.email,c.display_name
                   FROM exclusive_connection_leases l LEFT JOIN provider_connections c ON l.connection_id=c.id
                   WHERE l.lease_owner_hash=? AND l.api_key_id=? AND l.generation=? AND l.state=? AND (?!='status' OR c.id IS NOT NULL)";
        let result = db.query_row(sql, params![hash,key,g,state,action], |r| {
            let text = |n: usize| r.get::<_,Option<String>>(n).map(Option::unwrap_or_default);
            let mut out = json!({
                "state": state, "generation": g,
                "acquiredAt": text(0)?, "renewedAt": text(1)?, "expiresAt": text(2)?
            });
            if action == "status" {
                let provider = text(3)?;
                let label = if provider.starts_with("openai-compatible-") {
                    "Compatible (openai)"
                } else if provider.starts_with("anthropic-compatible-") {
                    "Compatible (anthropic)"
                } else if provider.starts_with("claude-code-compatible-") {
                    "CC Compatible"
                } else {
                    &provider
                };
                let name = text(4)?;
                let name = name.trim();
                let generated = matches!(text(5)?.as_str(), "oauth" | "access_token")
                    && [text(6)?,text(7)?].iter().any(|s| s.trim().eq_ignore_ascii_case(name));
                out["connection"] = json!({
                    "displayName": (!name.is_empty() && !name.contains('@') && !generated).then_some(name),
                    "provider": label
                });
            }
            Ok(out)
        }).optional()?;
        Ok(result.map_or_else(stale, |v| response(200, v)))
    }
}
