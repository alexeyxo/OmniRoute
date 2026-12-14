use super::*;
use axum::{
    extract::Path,
    http::{HeaderMap, Uri},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
const BASE: &str = "https://radar.omniroute.online";
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .expect("Radar HTTP")
});
pub(super) fn routes() -> Router<App> {
    let mut r = Router::new().route("/api/radar/star", axum::routing::delete(handle));
    for path in [
        "sync",
        "sync-all",
        "intel/sync",
        "offers/sync",
        "promotions/sync",
        "promotions/{id}/feedback",
        "star/start",
        "star/recheck",
        "star/poll",
    ] {
        r = r.route(&format!("/api/radar/{path}"), post(handle))
    }
    r
}
fn base() -> String {
    env::var("RADAR_FEED_URL")
        .unwrap_or_else(|_| BASE.into())
        .trim_end_matches('/')
        .to_string()
}
fn verified(bytes: &[u8], sig: &str) -> bool {
    let keys = env::var("RADAR_FEED_PUBKEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| vec![s])
        .unwrap_or_else(|| {
            vec![
                "MCowBQYDK2VwAyEAgTRJp8E45rtMLo7LiigexGl230wGiV5/sZddXFfQUdY=".into(),
                "MCowBQYDK2VwAyEAHUg6fef73C/QRg3cfOBjj4iiiZEa9StjbXqsH7YjkRo=".into(),
            ]
        });
    let Ok(sig) = STANDARD.decode(sig.trim()) else {
        return false;
    };
    keys.iter().any(|s| {
        let der = s
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .map(str::trim)
            .collect::<String>();
        let Ok(key) = STANDARD.decode(der) else {
            return false;
        };
        key.len() == 44
            && key[..12] == [48, 42, 48, 5, 6, 3, 43, 101, 112, 3, 33, 0]
            && ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &key[12..])
                .verify(bytes, &sig)
                .is_ok()
    })
}
async fn limited(mut r: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let mut b = vec![];
    while let Some(c) = r.chunk().await? {
        anyhow::ensure!(b.len() + c.len() <= max, "response too large");
        b.extend_from_slice(&c)
    }
    Ok(b)
}
fn version(v: &str) -> Vec<u64> {
    let mut parts = v
        .split('.')
        .map(|s| s.parse().unwrap_or(0))
        .collect::<Vec<_>>();
    while parts.last() == Some(&0) {
        parts.pop();
    }
    parts
}
async fn sync(app: &App, kind: &'static str) -> Result<Value> {
    if !app.store.run(feeds::opted_in).await? {
        return Ok(json!({"status":"opt_out"}));
    }
    let mut req = CLIENT.get(format!("{}/v1/{kind}/latest", base()));
    if kind != "referrals"
        && base() == BASE
        && let Some(pass) = saved(app, false).await?
    {
        req = req.bearer_auth(pass)
    }
    let Ok(res) = req.send().await else {
        return Ok(json!({"status":"error","reason":"Feed request failed"}));
    };
    if res.status() == 401 {
        return Ok(json!({"status":"star_required"}));
    }
    if res.status() == 404 && kind == "intel" {
        app.store
            .run(|db| {
                db.execute("DELETE FROM radar_intel_cache", [])?;
                Ok(())
            })
            .await?;
        return Ok(json!({"status":"unpublished"}));
    }
    if !res.status().is_success() {
        return Ok(
            json!({"status":"error","reason":format!("Feed request failed with status {}",res.status().as_u16())}),
        );
    }
    let field = |k: &str| {
        res.headers()
            .get(k)
            .and_then(|s| s.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let signature = field("x-omniroute-feed-signature");
    let tier = field("x-omniroute-feed-tier");
    if kind == "promotions" && tier != "live" {
        return Ok(json!({"status":"wrong_tier"}));
    }
    let Ok(bytes) = limited(res, 10 * 1024 * 1024).await else {
        return Ok(json!({"status":"too_large"}));
    };
    if !verified(&bytes, &signature) {
        return Ok(json!({"status":"invalid_signature"}));
    }
    let payload = String::from_utf8(bytes).unwrap_or_default();
    let v: Value = serde_json::from_str(&payload).unwrap_or_default();
    let valid = if kind == "catalog" {
        feeds::SCHEMAS[kind].is_valid(&v)
            && v["models"].as_array().is_some_and(|a| {
                a.iter()
                    .all(|m| catalog::valid_model(m, v["schemaVersion"] == 1))
            })
    } else {
        feeds::parse(kind, json!({"version":v["version"]}), &payload).is_some()
    };
    if !valid {
        return Ok(json!({"status":"invalid_schema"}));
    }
    app.store.run(move|db|{
 let tx=db.unchecked_transaction()?;
 if !feeds::opted_in(&tx)?{return Ok(json!({"status":"opt_out"}))}
 let ver=v["version"].as_str().unwrap_or_default();let at=v["generatedAt"].as_str().unwrap_or_default();
 let tier=match tier.as_str(){"live"|"community"|"supporter"=>tier.as_str(),_=>v["tier"].as_str().unwrap_or("community")};
 let when=chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true);
 let table=if kind=="catalog"{"radar_feed_cache".to_owned()}else{format!("radar_{kind}_cache")};
 if let Some((old,_))=feeds::read(&tx,kind)?{
 let prior=old["version"].as_str().unwrap_or_default();
 let stale=if kind=="referrals"{at<=prior}else{version(ver)<=version(prior)};
 if stale{if ver==prior||at==prior{tx.execute(&format!("UPDATE {table} SET fetched_at=? WHERE id=1"),[when])?;tx.commit()?}return Ok(json!({"status":"stale"}))}}
 let result=match kind{
 "catalog"=>{tx.execute("INSERT OR REPLACE INTO radar_feed_cache(id,version,tier,payload,signature,fetched_at,generated_at) VALUES(1,?,?,?,?,?,?)",params![ver,tier,payload,signature,when,at])?;json!({"status":"updated","tier":tier,"version":ver})}
 "referrals"=>{tx.execute("INSERT OR REPLACE INTO radar_referrals_cache VALUES(1,?,?,?,?,?)",params![at,tier,payload,signature,when])?;json!({"status":"updated","generatedAt":at,"tier":tier})}
 _=>{let sql=match kind{"intel"=>"INSERT OR REPLACE INTO radar_intel_cache(id,version,tier,payload,signature,supporter_identity,fetched_at) VALUES(1,?,'live',?,?,'',?)","offers"=>"INSERT OR REPLACE INTO radar_offers_cache(id,version,tier,payload,signature,fetched_at) VALUES(1,?,'live',?,?,?)",_=>"INSERT OR REPLACE INTO radar_promotions_cache(id,version,payload,signature,fetched_at) VALUES(1,?,?,?,?)"};
 tx.execute(sql,params![ver,payload,signature,when])?;json!({"status":"updated","version":ver})}};
 tx.commit()?;Ok(result)
 }).await
}
fn problem(n: u16, message: &str, code: &str) -> Response {
    (StatusCode::from_u16(n).unwrap(),Json(json!({"error":{"message":message,"type":if n>=500{"server_error"}else{"invalid_request_error"},"code":code}}))).into_response()
}
async fn handle(
    State(app): State<App>,
    uri: Uri,
    Path(p): Path<BTreeMap<String, String>>,
    h: HeaderMap,
    fixture: Option<axum::Extension<crate::AudioFixturePort>>,
    b: Bytes,
) -> Response {
    let path = uri.path().trim_start_matches("/api/radar/");
    let mut r = if disabled() {
        problem(404, "Not found", "model_not_found")
    } else if !auth::valid(&app, &h) {
        problem(401, "Unauthorized", "invalid_api_key")
    } else if b.len() > 1024 {
        problem(413, "Request body too large", "request_too_large")
    } else {
        let v = if b.iter().all(u8::is_ascii_whitespace) {
            json!({})
        } else {
            serde_json::from_slice(&b).unwrap_or_default()
        };
        execute(&app, path, &p, v, fixture.map(|p| p.0.0))
            .await
            .unwrap_or_else(internal)
    };
    for (k, v) in CORS {
        r.headers_mut().insert(k, HeaderValue::from_static(v));
    }
    if path.starts_with("star") {
        r.headers_mut()
            .insert("cache-control", HeaderValue::from_static("no-store"));
    }
    r
}
async fn execute(
    app: &App,
    path: &str,
    p: &BTreeMap<String, String>,
    v: Value,
    fixture: Option<u16>,
) -> Result<Response> {
    let invalid = || problem(400, "Invalid request body", "bad_request");
    if let Some(id) = p.get("id") {
        if v.as_object().is_none_or(|o| o.len() != 1)
            || !matches!(v["kind"].as_str(), Some("works" | "ended"))
        {
            return Ok(invalid());
        }
        let voter=app.store.run(|db|{if !feeds::opted_in(db)?{return Ok(None)}
 db.execute("INSERT OR IGNORE INTO key_value(namespace,key,value) VALUES('radar','voter_id',?)",[uuid::Uuid::new_v4().to_string()])?;
 Ok(Some(db.query_row("SELECT value FROM key_value WHERE namespace='radar' AND key='voter_id'",[],|r|r.get::<_,String>(0))?))}).await?;
        let Some(voter) = voter else {
            return Ok(problem(
                409,
                "Turn on Radar sync to vote",
                "radar_sync_opt_in_required",
            ));
        };
        let mut req = CLIENT
            .post(format!("{}/v1/promotions/feedback", base()))
            .json(&json!({"promotionId":id,"kind":v["kind"],"voterId":voter}));
        if base() == BASE
            && let Some(pass) = saved(app, false).await?
        {
            req = req.bearer_auth(pass)
        }
        return Ok(match req.send().await.map(|r| r.status().as_u16()) {
            Ok(200..=299) => Json(json!({"ok":true,"kind":v["kind"]})).into_response(),
            Ok(404) => problem(404, "Promotion not found", "model_not_found"),
            Ok(429) => problem(
                429,
                "Too many promotion feedback requests",
                "rate_limit_exceeded",
            ),
            Ok(400) => problem(400, "Invalid promotion feedback", "bad_request"),
            _ => problem(
                503,
                "Radar feedback is temporarily unavailable",
                "service_unavailable",
            ),
        });
    }
    if path != "star/poll" && v != json!({}) {
        return Ok(invalid());
    }
    if path.starts_with("star") {
        return star(app, path, v, fixture).await;
    }
    let mut result = json!({});
    if path == "sync-all" {
        for k in ["catalog", "referrals", "offers", "promotions", "intel"] {
            result[k] = sync(app, k).await?
        }
    } else {
        result = sync(
            app,
            match path {
                "intel/sync" => "intel",
                "offers/sync" => "offers",
                "promotions/sync" => "promotions",
                _ => "catalog",
            },
        )
        .await?
    }
    Ok(Json(result).into_response())
}
async fn saved(app: &App, github: bool) -> Result<Option<String>> {
    let data=app.store.run(move|db|Ok(db.query_row("SELECT star_pass_encrypted,star_github_token_encrypted FROM radar_settings WHERE id=1",[],|r|r.get::<_,Option<String>>(usize::from(github)))?)).await?;
    data.map(|s| app.shared.as_ref().unwrap().decode(s))
        .transpose()
}
struct Flow {
    code: String,
    until: Instant,
}
static FLOWS: LazyLock<tokio::sync::Mutex<BTreeMap<String, Flow>>> =
    LazyLock::new(Default::default);
async fn star(app: &App, path: &str, v: Value, fixture: Option<u16>) -> Result<Response> {
    let endpoint = |url: &str| {
        fixture.map_or_else(
            || url.to_owned(),
            |port| {
                format!(
                    "http://127.0.0.1:{port}/{}",
                    url.trim_start_matches("https://")
                )
            },
        )
    };
    let json = |v: Value| Ok(Json(v).into_response());
    let mut flows = FLOWS.lock().await;
    flows.retain(|_, v| v.until > Instant::now());
    if path == "star" {
        flows.clear();
        app.store.run(|db|{db.execute("UPDATE radar_settings SET star_github_token_encrypted=NULL,star_pass_encrypted=NULL,star_login=NULL,star_pass_expires_at=NULL WHERE id=1",[])?;Ok(())}).await?;
        return json(json!({"ok":true}));
    }
    let client =
        env::var("RADAR_STAR_GITHUB_CLIENT_ID").unwrap_or_else(|_| "Ov23liPRqm9pzquBqhfn".into());
    let token = if path == "star/recheck" {
        let Some(s) = saved(app, true).await? else {
            return Ok(problem(
                409,
                "Authorize GitHub to check the repository star",
                "star_login_required",
            ));
        };
        s
    } else {
        let start = path == "star/start";
        let id = v["flowId"].as_str().unwrap_or_default();
        let mut form = vec![("client_id", client.as_str())];
        if start {
            if client.is_empty() {
                return Ok(problem(
                    503,
                    "Radar star login is not configured",
                    "star_not_configured",
                ));
            }
            form.push(("scope", ""))
        } else {
            if v.as_object().is_none_or(|o| o.len() != 1) || uuid::Uuid::parse_str(id).is_err() {
                return Ok(problem(400, "Invalid request body", "bad_request"));
            }
            let Some(flow) = flows.get(id) else {
                return Ok(problem(404, "Radar star flow not found", "model_not_found"));
            };
            form.extend([
                ("device_code", flow.code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
        }
        let url = if start {
            "https://github.com/login/device/code"
        } else {
            "https://github.com/login/oauth/access_token"
        };
        let data = match CLIENT
            .post(endpoint(url))
            .header("accept", "application/json")
            .form(&form)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                serde_json::from_slice::<Value>(&limited(r, 4096).await.unwrap_or_default())
                    .unwrap_or_default()
            }
            _ => Value::Null,
        };
        if start {
            let Some(code) = data["device_code"].as_str().filter(|_| {
                data["verification_uri"] == "https://github.com/login/device"
                    && data["user_code"].is_string()
                    && data["expires_in"].is_u64()
            }) else {
                return Ok(problem(
                    502,
                    "GitHub device authorization is unavailable",
                    "bad_gateway",
                ));
            };
            let id = uuid::Uuid::new_v4().to_string();
            if flows.len() >= 32 {
                flows.pop_first();
            }
            flows.insert(
                id.clone(),
                Flow {
                    code: code.into(),
                    until: Instant::now()
                        + Duration::from_secs(data["expires_in"].as_u64().unwrap().min(3600)),
                },
            );
            return json(
                json!({"flowId":id,"userCode":data["user_code"],"verificationUri":data["verification_uri"],"expiresInSeconds":data["expires_in"],"intervalSeconds":data["interval"].as_u64().unwrap_or(5)}),
            );
        }
        if !flows.get(id).is_some_and(|f| f.until > Instant::now()) {
            return Ok(problem(404, "Radar star flow not found", "model_not_found"));
        }
        let Some(s) = data["access_token"].as_str() else {
            let state = match data["error"].as_str() {
                Some("authorization_pending") => "pending",
                Some("slow_down") => "slow_down",
                Some("expired_token") => "expired",
                Some("access_denied") => "denied",
                _ => "unavailable",
            };
            if matches!(state, "expired" | "denied") {
                flows.remove(id);
            }
            return json(json!({"state":state}));
        };
        flows.remove(id);
        s.to_owned()
    };
    if base() != BASE && fixture.is_none() {
        return json(json!({"state":"unavailable"}));
    }
    let Ok(r) = CLIENT
        .post(endpoint(&format!("{BASE}/api/star/verify")))
        .json(&json!({"githubToken":token}))
        .send()
        .await
    else {
        return json(json!({"state":"unavailable"}));
    };
    let n = r.status().as_u16();
    let data: Value =
        serde_json::from_slice(&limited(r, 4096).await.unwrap_or_default()).unwrap_or_default();
    if n == 200
        && data["pass"]
            .as_str()
            .is_some_and(|p| p.starts_with("osp1."))
        && data["login"].is_string()
        && data["expiresAt"]
            .as_str()
            .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
    {
        let sec = app.shared.as_ref().unwrap();
        let pass = sec.encode(data["pass"].as_str().unwrap())?;
        let saved = sec.encode(&token)?;
        anyhow::ensure!(
            pass.starts_with("enc:") && saved.starts_with("enc:"),
            "Radar encryption unavailable"
        );
        let d = data.clone();
        app.store.run(move|db|{db.execute("UPDATE radar_settings SET star_pass_encrypted=?,star_github_token_encrypted=?,star_login=?,star_pass_expires_at=? WHERE id=1",params![pass,saved,d["login"].as_str(),d["expiresAt"].as_str()])?;Ok(())}).await?;
        return json(
            json!({"state":"unlocked","login":data["login"],"expiresAt":data["expiresAt"]}),
        );
    }
    if matches!(n, 401 | 403) {
        app.store.run(|db|{db.execute("UPDATE radar_settings SET star_pass_encrypted=NULL,star_login=NULL,star_pass_expires_at=NULL WHERE id=1",[])?;Ok(())}).await?;
    }
    json(match n {
        401 => json!({"state":"token_invalid"}),
        403 => json!({"state":"not_starred"}),
        429 => json!({"state":"rate_limited","retryAfterSeconds":data["retryAfterSeconds"]}),
        _ => json!({"state":"unavailable"}),
    })
}
