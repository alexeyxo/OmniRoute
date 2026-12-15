//! Passkey registration and discoverable sign-in for the single dashboard account.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use protocol::{Rp, StateData};
use std::{collections::VecDeque, sync::Mutex, time::Instant};
mod input;
mod protocol;
mod storage;

const BAD_ORIGIN: &str = "The request origin is not allowed for passkeys.";
const EXPIRED: &str = "This passkey challenge expired or was already used.";
const INVALID: &str = "The passkey could not be verified.";
const LIMIT: &str = "Passkey limit reached (20).";
const SIGN_IN: &str = "Sign in to manage passkeys.";
const DISABLED: &str = "Passkey sign-in is not available.";
const COOKIE: &str = "passkey_challenge";
const TTL: Duration = Duration::from_secs(300);

pub(crate) fn matches(path: &str) -> bool {
    matches!(
        path,
        "/api/auth/passkey/register/options"
            | "/api/auth/passkey/register/verify"
            | "/api/auth/passkey/login/options"
            | "/api/auth/passkey/login/verify"
    )
}

struct Ticket {
    id: String,
    origin: String,
    peer: Option<IpAddr>,
    session: Option<String>,
    created: Instant,
    state: StateData,
}
#[derive(Default)]
pub(crate) struct Challenges {
    register: Mutex<VecDeque<Ticket>>,
    login: Mutex<VecDeque<Ticket>>,
}
impl Challenges {
    fn queue(&self, register: bool) -> std::sync::MutexGuard<'_, VecDeque<Ticket>> {
        let mut q = if register {
            &self.register
        } else {
            &self.login
        }
        .lock()
        .unwrap();
        while q.front().is_some_and(|t| t.created.elapsed() >= TTL) {
            q.pop_front();
        }
        q
    }
    fn issue(
        &self,
        origin: String,
        peer: Option<IpAddr>,
        session: Option<String>,
        state: StateData,
    ) -> Option<String> {
        let register = session.is_some();
        let mut q = self.queue(register);
        if peer.is_some() && q.iter().filter(|t| t.peer == peer).count() >= 5 {
            return None;
        }
        let cap = if register { 100 } else { 1000 };
        if q.len() >= cap {
            q.pop_front();
        }
        let id = B64.encode(rand::random::<[u8; 16]>());
        q.push_back(Ticket {
            id: id.clone(),
            origin,
            peer,
            session,
            created: Instant::now(),
            state,
        });
        Some(id)
    }
    fn take(&self, session: Option<&str>, id: &str) -> Option<Ticket> {
        let mut q = self.queue(session.is_some());
        let index = q.iter().position(|t| t.id == id)?;
        q.remove(index).filter(|t| t.session.as_deref() == session)
    }
}
fn with_cookie(mut r: Response, id: &str, tls: bool) -> Response {
    let ttl = if id.is_empty() { 0 } else { TTL.as_secs() };
    let secure = if tls { "; Secure" } else { "" };
    r.headers_mut().append(SET_COOKIE,format!("{COOKIE}={id}; HttpOnly; SameSite=Strict; Path=/api/auth/passkey; Max-Age={ttl}{secure}").parse().unwrap());
    r
}

struct Context {
    app: App,
    peer: Option<IpAddr>,
    tls: bool,
    local: bool,
    session: Option<Value>,
    action: &'static str,
}
pub(super) async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Peer,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Response {
    let register = uri.path().contains("/register/");
    let verify = uri.path().ends_with("/verify");
    let session = if register {
        let Some(claims) = sessions::claims(&app, &headers, false)
            .filter(|v| v["jti"].as_str().is_some_and(|s| !s.is_empty()))
        else {
            return problem(401, SIGN_IN);
        };
        Some(claims)
    } else {
        None
    };
    let data = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else if let Ok(v) = serde_json::from_slice(&body) {
        v
    } else {
        return problem(400, "Invalid JSON body");
    };
    if !input::validate(&data, register, verify) {
        return problem(
            400,
            match (register, verify) {
                (true, false) => "Current password is required.",
                (true, true) => "Invalid passkey registration.",
                _ => "Invalid passkey assertion.",
            },
        );
    }
    let peer = address(&peer);
    let tls = sessions::secure(&headers);
    let local = host_operator(peer, &headers);
    let action = match (register, verify) {
        (true, false) => "auth.passkey.register.password",
        (true, true) => "auth.passkey.register.failed",
        (false, false) => "auth.passkey.login.options",
        (false, true) => "auth.passkey.login.failed",
    };
    let context = Context {
        app,
        peer,
        tls,
        local,
        action,
        session,
    };
    let result = context
        .process(&headers, data, verify)
        .await
        .unwrap_or_else(failed);
    if verify {
        with_cookie(result, "", tls)
    } else {
        result
    }
}

impl Context {
    async fn process(&self, headers: &HeaderMap, data: Value, verify: bool) -> Result<Response> {
        let server = self.app.server.as_ref().unwrap();
        let jti = self.session.as_ref().and_then(|s| s["jti"].as_str());
        let ticket = if verify {
            let id = sessions::cookie_value(headers, COOKIE).unwrap_or_default();
            let Some(t) = server.passkey_challenges.take(jti, id) else {
                return Ok(problem(400, EXPIRED));
            };
            Some(t)
        } else {
            None
        };
        let Some(rp) = Rp::resolve(headers, self.peer) else {
            return Ok(problem(400, BAD_ORIGIN));
        };
        if ticket.as_ref().is_some_and(|t| t.origin != rp.origin) {
            return Ok(problem(400, BAD_ORIGIN));
        }
        let register = jti.is_some();
        let (settings, allowed) = self
            .app
            .store
            .run(move |db| {
                let settings = dashboard::values(db, "settings")?;
                let available =
                    register || passkeys::available(db, passkeys::modes(db, &settings)?.1)?;
                Ok((settings, available))
            })
            .await?;
        if !allowed {
            return Ok(problem(404, DISABLED));
        }
        let enabled = settings.get("bruteForceProtection") != Some(&Value::Bool(false));
        let attempt = match server.login_attempts.start(self.peer, enabled) {
            Ok(a) => a,
            Err(seconds) => {
                let peer = self.peer;
                let action = format!("{}.locked", self.action);
                self.app
                    .store
                    .run(move |db| {
                        audit(
                            db,
                            &action,
                            false,
                            peer,
                            json!({"retryAfterSeconds":seconds}),
                        )
                    })
                    .await?;
                return Ok(locked(seconds, Lockout::Passkey));
            }
        };
        if register {
            let password = data["currentPassword"].as_str().unwrap();
            match password_matches(&settings, password.to_owned()).await {
                None => {
                    return Ok(problem(
                        403,
                        "No password configured. Complete onboarding first.",
                    ));
                }
                Some(false) => return self.reject(&attempt, "Invalid current password.").await,
                Some(true) if !self.local && password == "CHANGEME" => {
                    return Ok(problem(
                        403,
                        "The management password is still set to the well-known default. Change it from localhost before adding a passkey remotely.",
                    ));
                }
                Some(true) => attempt.success(),
            }
        }
        match ticket.map(|t| t.state) {
            None => {
                let registration = if register {
                    let excluded = self.app.store.run(storage::excluded).await?;
                    if excluded.len() >= 20 {
                        return Ok(problem(409, LIMIT));
                    }
                    Some((server.jwt.as_str(), excluded))
                } else {
                    None
                };
                let (options, state) = rp.options(registration)?;
                let Some(id) = server.passkey_challenges.issue(
                    rp.origin,
                    self.peer,
                    jti.map(str::to_owned),
                    state,
                ) else {
                    return Ok(problem(
                        429,
                        "Too many passkey ceremonies. Try again later.",
                    ));
                };
                Ok(with_cookie(reply(options), &id, self.tls))
            }
            Some(StateData::Register(state)) => {
                let host = rp.host.clone();
                let Ok(key) = tokio::task::spawn_blocking(move || rp.register(data, state)).await?
                else {
                    return self.reject(&attempt, INVALID).await;
                };
                let claims = self.session.clone().unwrap();
                self.app
                    .store
                    .run(move |db| storage::register(db, key, host, claims, settings))
                    .await
            }
            Some(StateData::Login(state)) => {
                let id = data["id"].as_str().unwrap().to_owned();
                let host = rp.host.clone();
                let lookup = (id.clone(), host.clone());
                let Some(stored) = self
                    .app
                    .store
                    .run(move |db| storage::find(db, lookup))
                    .await?
                else {
                    return self.reject(&attempt, INVALID).await;
                };
                let Ok((counter, stored)) = tokio::task::spawn_blocking(move || {
                    rp.login(data, state, &stored).map(|c| (c, stored))
                })
                .await?
                else {
                    return self.reject(&attempt, INVALID).await;
                };
                let app = self.app.clone();
                let tls = self.tls;
                let local = self.local;
                let result = self
                    .app
                    .store
                    .run(move |db| {
                        let tx = db.unchecked_transaction()?;
                        if !storage::advance(&tx, &id, &host, stored, counter)? {
                            return Ok(None);
                        }
                        let mfa = factor::state(&tx)?.is_some() && !(local && recovery());
                        let response = if mfa {
                            audit(
                                &tx,
                                "auth.passkey.login.mfa_required",
                                false,
                                None,
                                json!({"passkeyId":id}),
                            )?;
                            sessions::challenge(&app, tls, Some(&id))?
                        } else {
                            audit(
                                &tx,
                                "auth.passkey.login.success",
                                true,
                                None,
                                json!({"passkeyId":id,"rpId":host}),
                            )?;
                            let mut r = reply(json!({"success":true}));
                            r.headers_mut().append(
                                SET_COOKIE,
                                session_header(&sessions::token(&app, Some(&id))?, tls),
                            );
                            r
                        };
                        tx.commit()?;
                        Ok(Some((mfa, response)))
                    })
                    .await?;
                let Some((mfa, response)) = result else {
                    return self.reject(&attempt, INVALID).await;
                };
                if !mfa {
                    attempt.success();
                }
                Ok(response)
            }
        }
    }
    async fn reject(&self, attempt: &attempts::Attempt, message: &str) -> Result<Response> {
        let blocked = attempt.failure();
        let peer = self.peer;
        let action = self.action;
        self.app
            .store
            .run(move |db| audit(db, action, false, peer, json!({"lockedOut":blocked})))
            .await?;
        Ok(if blocked {
            locked(900, Lockout::Passkey)
        } else {
            problem(401, message)
        })
    }
}
