//! Manual sign-in records provided by the dashboard. Never take a verification URL from input.
use super::*;
use crate::native::specialty::{client, fetch, url};
use sha2::{Digest, Sha256};
type Fixture = Option<axum::Extension<AudioFixturePort>>;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/providers/{id}/refresh-token", post(refresh))
        .route("/api/oauth/kiro/api-key", post(import))
        .route("/api/oauth/codex/import-token", post(import))
        .route("/api/oauth/codex/import", post(import))
        .route("/api/oauth/{provider}/import-export", post(import))
        .route("/api/oauth/{provider}/paste-credentials", post(import))
}
fn expiry(claims: &Value) -> Option<String> {
    claims["exp"]
        .as_i64()
        .and_then(|x| x.checked_mul(1000))
        .and_then(|ms| time(&json!(ms)))
}
fn error(n: u16, m: &str) -> Result<Response> {
    status(n, relay::error_body(n, m))
}
async fn refresh(
    State(app): State<App>,
    Path(id): Path<String>,
    h: HeaderMap,
    f: Fixture,
) -> Response {
    if !auth::valid(&app, &h) {
        return login::unauthorized();
    }
    refresh_kimi(app, id, f).await.unwrap_or_else(internal)
}
async fn refresh_kimi(app: App, id: String, f: Fixture) -> Result<Response> {
    let key = id.clone();
    let row=app.store.run(move |db|Ok(db.query_row("SELECT provider,coalesce(refresh_token,'') FROM provider_connections WHERE id=?",[key],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?)).await?;
    let Some((provider, old)) = row else {
        return error(404, &format!("Provider connection {id} not found"));
    };
    if !matches!(
        provider.to_ascii_lowercase().as_str(),
        "kimi-web" | "kimi_web"
    ) {
        return error(
            400,
            &format!("Manual token refresh not supported for provider {provider}"),
        );
    }
    let secret = app.shared.as_ref().unwrap();
    let token = secret.decode(old.clone())?;
    if token.is_empty() {
        return error(400, "No refresh_token provided");
    }
    let req = client()?
        .get(url("https://www.kimi.ai/api/auth/token/refresh", &f))
        .header("Origin", "https://www.kimi.ai")
        .bearer_auth(&token);
    let Ok((s, v)) = fetch(req).await else {
        return error(502, "Failed to refresh Kimi token");
    };
    let access = text(&v["access_token"]);
    if !s.is_success() || access.is_empty() {
        return error(400, "Failed to refresh Kimi token");
    }
    let user = claims(access);
    let expires = expiry(&user);
    let ts = expires.clone();
    let new = secret.encode(access)?;
    let refresh = if text(&v["refresh_token"]).is_empty() {
        old.clone()
    } else {
        secret.encode(text(&v["refresh_token"]))?
    };
    let n=app.store.run(move|db|Ok(db.execute("UPDATE provider_connections SET api_key=?1,access_token=?1,refresh_token=?2,token_expires_at=?3,expires_at=?3,updated_at=?4 WHERE id=?5 AND provider=?6 AND refresh_token=?7",params![new,refresh,ts,now(),id,provider,old])?)).await?;
    if n != 1 {
        return error(409, "Connection changed during refresh");
    }
    ok(
        json!({"success":true,"message":"Token refreshed successfully","expiresAt":expires,"user":{"userId":user["sub"],"region":user["region"],"spaceId":user["space_id"]}}),
    )
}
async fn import(
    State(app): State<App>,
    uri: Uri,
    Query(q): Query<Params>,
    h: HeaderMap,
    f: Fixture,
    b: Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return login::unauthorized();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&b) else {
        if uri.path().ends_with("/api-key") {
            return status(400,json!({"error":{"message":"Invalid request","details":[{"field":"body","message":"Invalid JSON body"}]}})).unwrap();
        }
        return fail(400, "Invalid or empty JSON body").unwrap();
    };
    let route = uri.path().trim_start_matches("/api/oauth/");
    match route {
        "kiro/api-key" => kiro(app, &v, &q, f).await,
        "codex/import-token" => codex(app, &v, f).await,
        _ => batch(app, route, &v, f).await,
    }
    .unwrap_or_else(internal)
}
async fn kiro(app: App, v: &Value, q: &Params, f: Fixture) -> Result<Response> {
    let api = text(&v["apiKey"]);
    if api.is_empty() {
        return fail(400, "API key is required");
    }
    let regions: &[&str] = match text(&v["region"]).to_ascii_lowercase().as_str() {
        "" | "auto" => &["us-east-1", "eu-central-1"],
        "us-east-1" => &["us-east-1"],
        "eu-central-1" => &["eu-central-1"],
        _ => return fail(400, "Invalid region"),
    };
    let c = client()?;
    for &region in regions {
        let target =
            format!("https://q.{region}.amazonaws.com/ListAvailableModels?origin=AI_EDITOR");
        let Ok((s, models)) = fetch(
            c.get(url(&target, &f))
                .bearer_auth(api)
                .header("tokentype", "API_KEY"),
        )
        .await
        else {
            continue;
        };
        if !s.is_success() || !models["models"].is_array() {
            continue;
        }
        let (p, label) = if q.get("targetProvider").is_some_and(|x| x == "amazon-q") {
            ("amazon-q", "Amazon Q")
        } else {
            ("kiro", "Kiro")
        };
        let name = format!(
            "{label} API Key ({region}, {})",
            &format!("{:x}", Sha256::digest(api.as_bytes()))[..8]
        );
        let ctx = app.clone();
        let key = api.to_string();
        return app.store.run(move |db| {
                let tx = db.unchecked_transaction()?;
                let email = claims(&key);
                let a = Account {
                    provider: p,
                    kind: "apikey",
                    name,
                    email: text(&email["email"]),
                    access: &key,
                    key: &key,
                    expires: Some((Utc::now() + chrono::Duration::days(365)).to_rfc3339()),
                    data: json!({"region":region,"authMethod":"api_key","provider":"API Key","profileArn":models["profileArn"]}),
                    test: "active",
                    ..Default::default()
                };
                let prior=tx.query_row("SELECT id FROM provider_connections WHERE provider=? AND auth_type='apikey' AND name=?",params![p,a.name],|r|r.get(0)).optional()?;
                let saved = a.save(&tx, &ctx, prior)?;
                tx.commit()?;
                let mut connection=json!({"id":saved["id"],"provider":p});
                if saved["email"].is_string(){connection["email"]=saved["email"].clone();}
                ok(json!({"success":true,"connection":connection}))
        }).await;
    }
    error(400, "Invalid Kiro API key")
}
async fn codex(app: App, v: &Value, f: Fixture) -> Result<Response> {
    let access = first(&v["accessToken"], &v["session"]["accessToken"]);
    let name = text(&v["name"]).to_owned();
    if access.is_empty() {
        return error(400, "Access token is required");
    }
    let mut data = json!({});
    let email;
    if access.starts_with("at-") {
        let Ok((s, m)) = fetch(
            client()?
                .get(url(
                    "https://auth.openai.com/api/accounts/v1/user-auth-credential/whoami",
                    &f,
                ))
                .bearer_auth(access),
        )
        .await
        else {
            return error(502, "Unable to validate personal access token");
        };
        if !s.is_success()
            || ["chatgpt_account_id", "chatgpt_user_id", "chatgpt_plan_type"]
                .iter()
                .any(|k| text(&m[*k]).is_empty())
            || !m["chatgpt_account_is_fedramp"].is_boolean()
        {
            return error(400, "Invalid personal access token");
        }
        data = json!({"authMethod":"personal_access_token","chatgptAccountId":m["chatgpt_account_id"],"workspaceId":m["chatgpt_account_id"],"chatgptUserId":m["chatgpt_user_id"],"chatgptPlanType":m["chatgpt_plan_type"],"chatgptAccountIsFedramp":m["chatgpt_account_is_fedramp"]});
        email = text(&m["email"]).to_owned();
    } else {
        let m = claims(access);
        email = first(&m["https://api.openai.com/profile"]["email"], &m["email"]).to_owned();
        let auth = &m["https://api.openai.com/auth"];
        for (k, key) in [
            ("chatgpt_account_id", "chatgptAccountId"),
            ("chatgpt_plan_type", "chatgptPlanType"),
        ] {
            if !text(&auth[k]).is_empty() {
                data[key] = auth[k].clone()
            }
        }
        if name.is_empty() && email.is_empty() && data["chatgptAccountId"].is_null() {
            return error(
                400,
                "Could not decode any account info from the access token and no name was provided",
            );
        }
    }
    let ctx = app.clone();
    let key = access.to_owned();
    app.store.run(move |db| {
            let tx = db.unchecked_transaction()?;
            let name = if !name.is_empty() {
                name
            } else if !email.is_empty() {
                email.clone()
            } else {
                first(&data["chatgptUserId"], &data["chatgptAccountId"]).to_string()
            };
            let a = Account {
                provider: "codex",
                kind: "access_token",
                name,
                email: &email,
                access: &key,
                test: "active",
                data,
                ..Default::default()
            };
            let saved = a.save(&tx, &ctx, None)?;
            tx.commit()?;
            ok(
                json!({"success":true,"connection":{"id":saved["id"],"provider":"codex","email":saved["email"],"name":saved["name"]}}),
            )
    }).await
}

async fn batch(app: App, route: &str, v: &Value, f: Fixture) -> Result<Response> {
    let (p, action) = route.split_once('/').unwrap();
    let paste = action == "paste-credentials";
    let codex = route == "codex/import";
    if !codex && !matches!(p, "antigravity" | "agy") {
        let msg = format!("{action} not supported for provider: {p}. Supported: antigravity, agy");
        return if paste {
            status(400, json!({"success":false,"error":msg}))
        } else {
            fail(400, msg)
        };
    }
    let blob;
    let records = if paste {
        blob = text(&v["blob"])
            .strip_prefix("omniroute-cred-v1.")
            .and_then(|s| URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_default();
        if blob["v"] != 1
            || blob["provider"] != p
            || text(&blob["tokens"]["access_token"]).is_empty()
        {
            return status(
                400,
                json!({"success":false,"error":"Invalid credentials or provider mismatch"}),
            );
        }
        &blob["tokens"]
    } else if codex || v.get("accounts").is_some() {
        &v["accounts"]
    } else {
        v
    };
    let entries = match records {
        Value::Object(_) => std::slice::from_ref(records),
        Value::Array(es) => es.as_slice(),
        _ => return fail(400, "accounts must be an object or an array of objects"),
    };
    if entries.is_empty() {
        return fail(400, "No accounts found in payload");
    }
    if entries.len() > 100 {
        return fail(400, "Too many accounts");
    }
    let mut results = vec![];
    let mut imported = 0;
    let c = client()?;
    for (index, e) in entries.iter().enumerate() {
        let invalid = |msg: &str| json!({"index":index,"ok":false,"error":msg});
        let t = e
            .get("tokens")
            .or_else(|| e.get("token").filter(|x| x.is_object()))
            .unwrap_or(e);
        let access = first(&t["access_token"], &t["accessToken"]).to_string();
        let refresh = first(&t["refresh_token"], &t["refreshToken"]).to_string();
        let identity = first(&t["id_token"], &t["idToken"]).to_string();
        if !e.is_object() {
            results.push(invalid("Record is not an object"));
            continue;
        }
        if access.is_empty() {
            results.push(invalid("Missing required field: access_token"));
            continue;
        }
        let mut data = json!({});
        let mut email = text(&e["email"]).to_string();
        let mut name = String::new();
        let expires;
        if codex {
            if !e["type"].is_null() && e["type"] != "codex" {
                results.push(invalid(&format!("Unsupported type: {}", text(&e["type"]))));
                continue;
            }
            if refresh.is_empty() {
                results.push(invalid("Missing required field: refresh_token"));
                continue;
            }
            let who = claims(&identity);
            if !text(&who["email"]).is_empty() {
                email = text(&who["email"]).to_string()
            }
            if email.is_empty() {
                results.push(invalid("Missing email (and id_token does not contain one)"));
                continue;
            }
            let info = &who["https://api.openai.com/auth"];
            let workspace = first(&info["chatgpt_account_id"], &t["account_id"]);
            if !workspace.is_empty() {
                data["workspaceId"] = json!(workspace);
                data["chatgptAccountId"] = json!(workspace)
            }
            let plan = first(&info["chatgpt_plan_type"], &e["chatgpt_plan_type"]);
            if !plan.is_empty() {
                data["chatgptPlanType"] = json!(plan)
            }
            expires = time(&e["expired"])
                .or_else(|| time(&e["expiresAt"]))
                .or_else(|| expiry(&claims(&access)));
            if expires
                .as_ref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .is_some_and(|d| d < Utc::now())
            {
                results.push(invalid(
                    "Expired access token. Sign in again before importing.",
                ));
                continue;
            }
        } else {
            if !e["provider"].is_null() && e["provider"] != p {
                results.push(invalid("Provider mismatch"));
                continue;
            }
            let profile = fetch(
                c.get(url("https://www.googleapis.com/oauth2/v2/userinfo", &f))
                    .bearer_auth(&access),
            )
            .await;
            let Some((_, user)) = profile.ok().filter(|(s, u)| {
                s.is_success()
                    && !text(&u["email"]).is_empty()
                    && u["verified_email"] != false
                    && (email.is_empty() || email.eq_ignore_ascii_case(text(&u["email"])))
            }) else {
                if paste {
                    return status(
                        400,
                        json!({"success":false,"error":"Could not verify account"}),
                    );
                }
                let mut failure = invalid(
                    "Failed to import account. Check credentials and provider availability.",
                );
                if let Some(email) = e["email"].as_str() {
                    failure["email"] = json!(email);
                }
                results.push(failure);
                continue;
            };
            email = text(&user["email"]).to_string();
            name = text(&user["name"]).to_string();
            expires = t["expires_in"]
                .as_i64()
                .filter(|s| (1..=86400).contains(s))
                .map(|s| (Utc::now() + chrono::Duration::seconds(s)).to_rfc3339());
        }
        if name.is_empty() {
            name = email.clone()
        }
        let provider = p.to_owned();
        let requested = if paste {
            text(&v["connectionId"]).to_string()
        } else {
            String::new()
        };
        let ctx = app.clone();
        let result = app.store.run(move |db| {
                let tx = db.unchecked_transaction()?;
                let a = Account {
                    provider: &provider,
                    kind: "oauth",
                    name,
                    email: &email,
                    access: &access,
                    refresh: &refresh,
                    identity: &identity,
                    expires,
                    data,
                    test: "active",
                    ..Default::default()
                };
                let prior:Option<String>=tx.query_row("SELECT id FROM provider_connections WHERE provider=?1 AND auth_type='oauth' AND email=?2 COLLATE NOCASE AND (?3='' OR id=?3) AND (?1!='codex' OR coalesce(json_extract(provider_specific_data,'$.workspaceId'),json_extract(provider_specific_data,'$.chatgptAccountId'),'')=?4) LIMIT 1",params![provider,email,requested,text(&a.data["workspaceId"])],|r|r.get(0)).optional()?;
                if !requested.is_empty() && prior.is_none() {
                    return Ok(None);
                }
                // Keep existing rotating credentials when the supplied copy cannot be proven newer.
                if let Some(id) = &prior
                    && (codex || refresh.is_empty())
                {
                    return Ok(Some(
                        json!({"id":id,"email":email,"name":a.name,"unchanged":true}),
                    ));
                }
                let saved = a.save(&tx, &ctx, prior)?;
                tx.commit()?;
                Ok(Some(saved))
        }).await?;
        let Some(saved) = result else {
            return fail(400, "Connection does not match account");
        };
        if paste {
            return ok(
                json!({"success":true,"connection":{"id":saved["id"],"provider":p,"email":saved["email"]}}),
            );
        }
        imported += 1;
        let mut out =
            json!({"index":index,"ok":true,"connectionId":saved["id"],"email":saved["email"]});
        if !codex {
            out["connectionEmail"] = saved["email"].clone();
            if let Some(email) = e["email"].as_str() {
                out["email"] = json!(email);
            } else {
                out.as_object_mut().unwrap().remove("email");
            }
        }
        if saved["unchanged"] == true {
            out["unchanged"] = json!(true)
        }
        results.push(out)
    }
    let failed = results.len() - imported;
    ok(
        json!({"success":failed==0,"imported":imported,"failed":failed,"total":results.len(),"results":results}),
    )
}
