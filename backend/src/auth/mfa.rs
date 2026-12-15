use super::*;
use attempts::Attempt;
use axum::http::Uri;
pub(super) const EXPIRED: &str = "Two-factor sign-in expired. Sign in with your password again.";
const ALREADY: &str = "Two-factor authentication is already enabled.";

pub(super) async fn status(State(app): State<App>) -> Response {
    app.store
        .run(|db| {
            let state = factor::state(db)?;
            let enabled_at = state.as_ref().and_then(|v| v["enabledAt"].as_str());
            Ok(reply(json!({"enabled":state.is_some(),"enabledAt":enabled_at,
            "backupCodesRemaining":state.as_ref().map_or(0,factor::count),"recoverySwitchSet":recovery()})))
        })
        .await
        .unwrap_or_else(failed)
}

pub(super) fn kind(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
        Some(Value::Number(_)) => "number",
    }
}
fn validate(op: &str, raw: &[u8]) -> Result<Value, Box<Response>> {
    let mut v: Value =
        serde_json::from_slice(raw).map_err(|_| Box::new(problem(400, "Invalid JSON body")))?;
    let mut errors = Vec::new();
    if !v.is_object() {
        errors.push(json!({"field":"","message":format!("Invalid input: expected object, received {}",kind(Some(&v)))}))
    } else {
        for field in ["password", "secret", "code"] {
            if field == "password" && op == "verify"
                || field == "secret" && op != "enable"
                || field == "code" && (op == "setup" || op == "disable" && v.get(field).is_none())
            {
                continue;
            }
            let Some(raw) = v[field].as_str() else {
                errors.push(json!({"field":field,"message":format!("Invalid input: expected string, received {}",kind(v.get(field)))}));
                continue;
            };
            let s = if field == "password" { raw } else { raw.trim() };
            let max = match (field, op) {
                ("password", _) => 1024,
                ("code", "enable") => 16,
                _ => 64,
            };
            let message = if field == "secret" {
                if (16..=103).contains(&s.len())
                    && s.bytes()
                        .all(|c| c.is_ascii_alphabetic() || matches!(c, b'2'..=b'7'))
                {
                    v[field] = json!(s.to_ascii_uppercase());
                    continue;
                }
                "Invalid string: must match pattern /^[A-Za-z2-7]{16,103}$/".into()
            } else if s.is_empty() {
                "Too small: expected string to have >=1 characters".into()
            } else if s.chars().count() > max {
                format!("Too big: expected string to have <={max} characters")
            } else {
                v[field] = json!(s);
                continue;
            };
            errors.push(json!({"field":field,"message":message}));
        }
    }
    if errors.is_empty() {
        Ok(v)
    } else {
        Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid request","details":errors}})),
            )
                .into_response(),
        ))
    }
}
pub(super) async fn post(
    State(app): State<App>,
    peer: Peer,
    headers: HeaderMap,
    uri: Uri,
    raw: axum::body::Bytes,
) -> Response {
    let op = uri.path().rsplit('/').next().unwrap();
    let input = match validate(op, &raw) {
        Ok(v) => v,
        Err(e) => return *e,
    };
    run(app, address(&peer), headers, op, input)
        .await
        .unwrap_or_else(failed)
}
async fn deny(
    app: &App,
    attempt: &Attempt,
    peer: Option<IpAddr>,
    op: &str,
    password: bool,
) -> Result<Response> {
    let blocked = attempt.failure();
    let reason = if password {
        "invalid_password"
    } else {
        "invalid_code"
    };
    let action = format!("auth.mfa.{op}_failed");
    app.store
        .run(move |db| {
            audit(
                db,
                &action,
                false,
                peer,
                json!({"reason":reason,"lockedOut":blocked}),
            )
        })
        .await?;
    Ok(if blocked {
        locked(900, Lockout::Mfa)
    } else if password {
        problem(401, "Invalid password.")
    } else if op == "enable" {
        problem(
            401,
            "Invalid verification code. Check the authenticator app and try again.",
        )
    } else {
        problem(401, "Invalid verification code.")
    })
}

async fn run(app: App, ip: Option<IpAddr>, h: HeaderMap, op: &str, v: Value) -> Result<Response> {
    let (settings, snapshot) = app
        .store
        .run(|db| Ok((dashboard::values(db, "settings")?, factor::state(db)?)))
        .await?;
    let disable = op == "disable";
    let verify = op == "verify";
    if !verify && !disable && snapshot.is_some() {
        return Ok(problem(409, ALREADY));
    }
    if disable && snapshot.is_none() {
        return Ok(problem(409, "Two-factor authentication is not enabled."));
    }
    let via_switch = disable && v.get("code").is_none();
    if via_switch && !(recovery() && host_operator(ip, &h)) {
        return Ok(problem(400, "Verification code is required."));
    }
    let guard = &app.server.as_ref().unwrap().login_attempts;
    let attempt = match guard.start(
        ip,
        settings.get("bruteForceProtection") != Some(&Value::Bool(false)),
    ) {
        Ok(a) => a,
        Err(seconds) => {
            let action = format!("auth.mfa.{op}.locked");
            app.store
                .run(move |db| audit(db, &action, false, ip, json!({"retryAfterSeconds":seconds})))
                .await?;
            return Ok(locked(seconds, Lockout::Mfa));
        }
    };
    let password = settings.get("password").cloned();
    let tls = sessions::secure(&h);
    let pending = if verify {
        let Some(claims) = sessions::claims(&app, &h, true) else {
            return Ok(problem(401, EXPIRED));
        };
        let copy = claims.clone();
        if !app.store.run(move |db| sessions::active(db, &copy)).await? {
            return Ok(problem(401, EXPIRED));
        }
        Some(claims)
    } else {
        match password_matches(&settings, v["password"].as_str().unwrap().into()).await {
            Some(true) => {}
            None if !disable => {
                return Ok(problem(
                    403,
                    "No password configured. Set a password first.",
                ));
            }
            _ => return deny(&app, &attempt, ip, op, true).await,
        }
        None
    };
    if op == "setup" {
        return Ok(reply(factor::enrollment()?));
    }
    let code = v["code"].as_str().unwrap_or_default();
    if op == "enable" {
        let secret = v["secret"].as_str().unwrap();
        if factor::match_code(secret, code).is_none() {
            return deny(&app, &attempt, ip, op, false).await;
        }
        let secrets = app.shared.as_ref().unwrap();
        ensure!(secrets.enabled(), "storage encryption unavailable");
        let encrypted = secrets.encode(secret)?;
        let (codes, hashes) = tokio::task::spawn_blocking(factor::backups).await??;
        return app
            .store
            .run(move |db| {
                let tx = db.unchecked_transaction()?;
                if factor::state(&tx)?.is_some() {
                    return Ok(problem(409, ALREADY));
                }
                if dashboard::values(&tx, "settings")?.get("password") != password.as_ref() {
                    return Ok(problem(401, "Invalid password."));
                }
                native::put(
                    &tx,
                    "dashboardMfa",
                    "state",
                    &json!({"secret":encrypted,"enabled":true,
                "backupCodeHashes":hashes,"lastTotpCounter":null,
                "enabledAt":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true)}),
                )?;
                audit(&tx, "auth.mfa.enabled", true, ip, json!({"backupCodes":codes.len()}))?;
                tx.commit()?;
                Ok(reply(json!({"success":true,"backupCodes":codes})))
            })
            .await;
    }
    let Some(snapshot) = snapshot else {
        let mut r = problem(401, EXPIRED);
        sessions::clear_pending(&mut r, tls);
        return Ok(r);
    };
    let proof = if via_switch {
        factor::Proof::Recovery
    } else if let Some(proof) = factor::check(&app, &snapshot, code.into()).await {
        proof
    } else {
        return deny(&app, &attempt, ip, op, false).await;
    };
    let state = app.clone();
    let answer = app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            if dashboard::values(&tx, "settings")?.get("password") != password.as_ref() || pending.as_ref().is_some_and(|v| !sessions::active(&tx, v).unwrap_or(false)) {
                return Ok(None);
            }
            let Some((method, remaining)) = factor::consume(&tx, &snapshot, proof, disable)? else { return Ok(None) };
            let response = if let Some(claims) = pending {
                audit(&tx, "auth.login.success", true, ip, json!({"secondFactor":method,"backupCodesRemaining":remaining,"secureCookie":tls}))?;
                sessions::finish(&state, &claims, tls, json!({"success":true,"method":method,"backupCodesRemaining":remaining}))?
            } else {
                audit(&tx, "auth.mfa.disabled", true, ip, json!({"secondFactor":method}))?;
                reply(json!({"success":true}))
            };
            tx.commit()?;
            Ok(Some(response))
        })
        .await?;
    if let Some(r) = answer {
        attempt.success();
        Ok(r)
    } else {
        deny(&app, &attempt, ip, op, false).await
    }
}
