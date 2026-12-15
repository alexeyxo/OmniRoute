//! Pair a remote CLI without creating a browser session.
use super::*;

pub(in crate::auth) async fn connect(
    State(app): State<App>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let input = match input::parse(&body, input::Kind::Connect) {
        Ok(v) => v,
        Err(e) => return *e,
    };
    let ip = address(&peer);
    run(app, ip, host_operator(ip, &headers), input)
        .await
        .unwrap_or_else(failure)
}
fn code_error(message: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error":message,"mfaRequired":true})),
    )
        .into_response()
}
async fn reject(
    app: &App,
    ip: Option<IpAddr>,
    action: &'static str,
    meta: Value,
    response: Response,
) -> Result<Response> {
    app.store
        .run(move |db| audit(db, action, false, ip, meta))
        .await?;
    Ok(response)
}
async fn invalid(
    app: &App,
    ip: Option<IpAddr>,
    attempt: &attempts::Attempt,
    password: bool,
) -> Result<Response> {
    let blocked = attempt.failure();
    let reason = if password {
        "invalid_password"
    } else {
        "invalid_second_factor"
    };
    let response = if blocked {
        locked(900, Lockout::Password)
    } else if password {
        error_json(StatusCode::UNAUTHORIZED, "Invalid password")
    } else {
        code_error("Invalid verification code")
    };
    reject(
        app,
        ip,
        "cli.connect.failed",
        json!({"reason":reason,"lockedOut":blocked}),
        response,
    )
    .await
}
async fn run(app: App, ip: Option<IpAddr>, local: bool, input: Value) -> Result<Response> {
    let (settings, mode, snapshot) = app
        .store
        .run(|db| {
            let settings = dashboard::values(db, "settings")?;
            let mode = passkeys::modes(db, &settings)?;
            Ok((settings, mode, factor::state(db)?))
        })
        .await?;
    if mode.2 == Some("oidc") {
        let message = "Password login is disabled when OIDC is active. Create an access token from the dashboard instead.";
        return reject(
            &app,
            ip,
            "cli.connect.password_disabled_by_oidc",
            json!({"reason":"password_login_disabled_when_oidc_active"}),
            error_json(StatusCode::FORBIDDEN, message),
        )
        .await;
    }
    let enabled = settings.get("bruteForceProtection") != Some(&Value::Bool(false));
    let attempt = match app
        .server
        .as_ref()
        .unwrap()
        .login_attempts
        .start(ip, enabled)
    {
        Ok(a) => a,
        Err(seconds) => {
            return reject(
                &app,
                ip,
                "cli.connect.locked",
                json!({"retryAfterSeconds":seconds}),
                locked(seconds, Lockout::Password),
            )
            .await;
        }
    };
    if mode.1 == "only" && !local {
        let mut response = reply(
            json!({"error":"Password login is disabled. Sign in to the dashboard with a passkey and create an access token there, or pair from the host itself.","passkeyOnly":true}),
        );
        *response.status_mut() = StatusCode::FORBIDDEN;
        return reject(
            &app,
            ip,
            "cli.connect.password_disabled_by_passkey",
            json!({"reason":"passkey_only_remote"}),
            response,
        )
        .await;
    }
    let password = input["password"].as_str().unwrap();
    match password_matches(&settings, password.to_owned()).await {
        None => {
            let body = json!({
                "error": "No password configured. Complete onboarding first.",
                "needsSetup": true,
            });
            return Ok((StatusCode::FORBIDDEN, Json(body)).into_response());
        }
        Some(false) => return invalid(&app, ip, &attempt, true).await,
        Some(true) if !local && password == "CHANGEME" => {
            let message = "The management password is still set to the well-known default. Pair the CLI from the host itself (loopback) and rotate the password first.";
            return reject(
                &app,
                ip,
                "cli.connect.insecure_default_blocked",
                json!({"reason":"well_known_default_password_non_loopback"}),
                error_json(StatusCode::FORBIDDEN, message),
            )
            .await;
        }
        Some(true) => {}
    }
    let bypass = local && recovery();
    let proof = if let Some(state) = snapshot.as_ref().filter(|_| !bypass) {
        let Some(code) = input["totp"].as_str() else {
            return reject(
                &app,
                ip,
                "cli.connect.mfa_required",
                json!({"reason":"missing_second_factor"}),
                code_error(
                    "Two-factor authentication is enabled. Provide a verification code (totp).",
                ),
            )
            .await;
        };
        let Some(proof) = factor::check(&app, state, code.to_owned()).await else {
            return invalid(&app, ip, &attempt, false).await;
        };
        Some(proof)
    } else {
        None
    };
    // Consume a single-use factor and issue the token in one transaction.
    let result = app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let current = dashboard::values(&tx, "settings")?;
            if current.get("password") != settings.get("password")
                || passkeys::modes(&tx, &current)? != mode
            {
                return Ok(None);
            }
            if !bypass {
                match (snapshot, proof) {
                    (Some(state), Some(proof)) => {
                        if factor::consume(&tx, &state, proof, false)?.is_none() {
                            return Ok(None);
                        }
                    }
                    _ => {
                        if factor::state(&tx)?.is_some() {
                            return Ok(None);
                        }
                    }
                }
            }
            let issued = create(&tx, &input, true)?;
            audit(
                &tx,
                "cli.connect.success",
                true,
                ip,
                json!({"tokenId":issued["id"],"scope":issued["scope"]}),
            )?;
            tx.commit()?;
            Ok(Some(issued))
        })
        .await?;
    if let Some(issued) = result {
        attempt.success();
        Ok(reply(issued))
    } else {
        invalid(&app, ip, &attempt, false).await
    }
}
