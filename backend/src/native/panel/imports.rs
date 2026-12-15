//! Explicit dashboard uploads. No probing local applications or their files.
use super::*;
mod login;
mod manual;
mod transfer;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use std::io::{Cursor, Read};
use uuid::Uuid;

pub(super) fn routes() -> Router<App> {
    let mut r = Router::new()
        .merge(login::routes())
        .merge(manual::routes())
        .merge(transfer::routes())
        .route("/authorize", get(callback))
        .route("/api/providers/import", post(bulk))
        .route("/api/providers/bulk", post(bulk));
    for p in ["agy", "claude", "codex"] {
        r = r.route(
            &format!("/api/providers/{p}-auth/zip-extract"),
            post(extract),
        );
    }
    r
}

const ZIP_LIMIT: usize = 11 * 1024 * 1024;
async fn extract(State(app): State<App>, req: Request) -> Response {
    if !auth::valid(&app, req.headers()) {
        return management::denied(StatusCode::UNAUTHORIZED, "Authentication required");
    }
    let Ok(b) = axum::body::to_bytes(req.into_body(), ZIP_LIMIT).await else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error":"ZIP file exceeds the 10 MB size limit","code":"file_too_large"})),
        )
            .into_response();
    };
    match tokio::task::spawn_blocking(move || unzip(b)).await {
        Ok(Ok(v)) => ([("cache-control", "no-store")], Json(v)).into_response(),
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":e.to_string(),"code":"extract_failed"})),
        )
            .into_response(),
        Err(e) => internal(e.into()),
    }
}
fn unzip(b: Bytes) -> Result<Value> {
    let mut z = zip::ZipArchive::new(Cursor::new(b)).map_err(|_| {
        anyhow::anyhow!("Could not parse ZIP archive — file may be corrupt or not a valid ZIP")
    })?;
    let names: Vec<_> = z
        .file_names()
        .filter(|s| s.to_ascii_lowercase().ends_with(".json"))
        .map(str::to_owned)
        .collect();
    anyhow::ensure!(!names.is_empty(), "ZIP archive contains no .json files");
    anyhow::ensure!(
        names.len() <= 50,
        "ZIP archive contains {} .json files — max allowed is 50",
        names.len()
    );
    let mut total = 0;
    let mut entries = vec![];
    for path in names {
        let f = z.by_name(&path)?;
        anyhow::ensure!(
            f.enclosed_name().is_some()
                && !path.contains("..")
                && !path.contains(['\r', '\n', '\0', '\\']),
            "ZIP entry path \"{path}\" is unsafe (no \"..\", absolute paths, or control characters allowed)"
        );
        let name = path.rsplit('/').next().unwrap();
        let limit = 256 * 1024;
        let mut buf = Vec::new();
        let declared = f.size();
        f.take(limit + 1).read_to_end(&mut buf)?;
        anyhow::ensure!(
            buf.len() <= limit as usize,
            "ZIP entry \"{name}\" is {declared} bytes — exceeds {limit} byte limit per file"
        );
        total += buf.len();
        anyhow::ensure!(
            total <= 10 * 1024 * 1024,
            "ZIP archive total uncompressed size exceeds 10485760 byte limit"
        );
        entries.push(match serde_json::from_slice::<Value>(&buf) {
            Ok(v) => json!({"name":name,"json":v,"parseError":null}),
            Err(_) => json!({"name":name,"json":null,"parseError":"Not valid JSON"}),
        })
    }
    Ok(json!({"entries":entries}))
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default().trim()
}
fn first<'a>(a: &'a Value, b: &'a Value) -> &'a str {
    if text(a).is_empty() { text(b) } else { text(a) }
}
fn claims(token: &str) -> Value {
    token
        .split('.')
        .nth(1)
        .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default()
}
fn time(v: &Value) -> Option<String> {
    v.as_i64()
        .and_then(DateTime::from_timestamp_millis)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .or_else(|| v.as_str().map(str::to_owned))
}
#[derive(Default)]
struct Account<'a> {
    provider: &'a str,
    kind: &'a str,
    name: String,
    email: &'a str,
    access: &'a str,
    refresh: &'a str,
    identity: &'a str,
    key: &'a str,
    expires: Option<String>,
    data: Value,
    priority: i64,
    global: Option<i64>,
    test: &'a str,
}
impl Account<'_> {
    fn save(&self, db: &Connection, app: &App, replace: Option<String>) -> Result<Value> {
        let secret = app.shared.as_ref().unwrap();
        let enc = |s: &str| (!s.is_empty()).then(|| secret.encode(s)).transpose();
        let id = replace.unwrap_or_else(|| Uuid::new_v4().to_string());
        let ts = now();
        let email = (!self.email.is_empty()).then_some(self.email);
        db.execute("INSERT INTO provider_connections(id,provider,auth_type,name,email,access_token,refresh_token,id_token,api_key,expires_at,token_expires_at,provider_specific_data,priority,global_priority,test_status,created_at,updated_at)
 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10,?11,?12,?13,?14,?15,?15)
 ON CONFLICT(id) DO UPDATE SET name=?4,email=coalesce(?5,email),access_token=?6,refresh_token=?7,id_token=?8,api_key=coalesce(?9,api_key),expires_at=?10,token_expires_at=?10,provider_specific_data=json_patch(coalesce(provider_specific_data,'{}'),?11),updated_at=?15,test_status=?14,is_active=1 WHERE provider=?2 AND auth_type=?3",
 params![id,self.provider,self.kind,self.name,email,enc(self.access)?,enc(self.refresh)?,enc(self.identity)?,enc(self.key)?,self.expires,self.data.to_string(),self.priority.max(1),self.global,self.test,ts])?;
        db.execute("INSERT INTO audit_log(action,target,resource_type,details) VALUES('provider.credentials.imported',?,'provider_credentials',?)",params![id,json!({"provider":self.provider}).to_string()])?;
        Ok(
            json!({"id":id,"provider":self.provider,"authType":self.kind,"name":self.name,"email":email,"testStatus":self.test,"isActive":true,"expiresAt":self.expires,"priority":self.priority.max(1)}),
        )
    }
}
// Project only the import metadata produced here. Storage can also contain secrets.
fn public_import(
    db: &Connection,
    mut value: Value,
    metadata: &Value,
    replaced: bool,
) -> Result<Value> {
    let id = text(&value["id"]).to_owned();
    let stored=db.query_row(
        "SELECT created_at,updated_at,priority,proxy_enabled,per_key_proxy_enabled,backoff_level,consecutive_use_count,rate_limit_protection,max_concurrent,rate_limit_overrides_json,quota_window_thresholds_json FROM provider_connections WHERE id=?",
        [&id], |row|crate::admin::row_value(row,false))?;
    value.as_object_mut().unwrap().retain(|_, v| !v.is_null());
    for k in [
        "createdAt",
        "updatedAt",
        "priority",
        "rateLimitOverrides",
        "quotaWindowThresholds",
    ] {
        value[k] = stored[k].clone();
    }
    value["providerSpecificData"] = metadata.clone();
    value["proxyEnabled"] = stored["proxyEnabled"].clone();
    value["perKeyProxyEnabled"] = stored["perKeyProxyEnabled"].clone();
    value["quotaVisible"] = json!(true);
    if replaced {
        for k in [
            "maxConcurrent",
            "backoffLevel",
            "consecutiveUseCount",
            "rateLimitProtection",
        ] {
            value[k] = stored[k].clone();
        }
    }
    Ok(value)
}
type Issue = (u16, &'static str, &'static str);
fn parse<'a>(
    p: &'a str,
    d: &'a Value,
    e: &'a Value,
    overwrite: bool,
) -> std::result::Result<Account<'a>, Issue> {
    let mut a = Account {
        provider: p,
        kind: "oauth",
        email: text(&e["email"]),
        test: "active",
        data: json!({"importedAt":now()}),
        ..Default::default()
    };
    match p {
        "codex" => {
            if !d["auth_mode"].is_null() && d["auth_mode"] != "chatgpt" {
                return Err((
                    400,
                    "Not a Codex auth.json — unexpected auth_mode value",
                    "invalid_auth_file",
                ));
            }
            let t = &d["tokens"];
            a.identity = first(&t["id_token"], &d["id_token"]);
            a.access = first(&t["access_token"], &d["access_token"]);
            a.refresh = first(&t["refresh_token"], &d["refresh_token"]);
            if a.identity.is_empty() {
                return Err((
                    400,
                    "id_token is missing or empty in the auth.json",
                    "missing_id_token",
                ));
            }
            if a.access.is_empty() {
                return Err((
                    400,
                    "access_token is missing or empty in the auth.json",
                    "missing_access_token",
                ));
            }
            if a.refresh.is_empty() {
                return Err((
                    400,
                    "refresh_token is missing or empty in the auth.json",
                    "missing_refresh_token",
                ));
            }
            let c = claims(a.identity);
            let auth = &c["https://api.openai.com/auth"];
            let mut workspace = first(&t["account_id"], &d["account_id"]);
            if workspace.is_empty() {
                workspace = first(&auth["chatgpt_account_id"], &c["chatgpt_account_id"])
            }
            if workspace.is_empty() {
                return Err((
                    400,
                    "Unable to derive account_id from the auth.json tokens",
                    "missing_account_id",
                ));
            }
            a.data["workspaceId"] = json!(workspace);
            let u = first(&auth["chatgpt_user_id"], &c["sub"]);
            a.data["chatgptUserId"] = json!((!u.is_empty()).then_some(u));
            a.expires = claims(a.access)["exp"]
                .as_i64()
                .or(c["exp"].as_i64())
                .and_then(|n| DateTime::from_timestamp(n, 0))
                .map(|d| d.to_rfc3339());
        }
        "claude" => {
            let t = &d["claudeAiOauth"];
            a.access = text(&t["accessToken"]);
            a.refresh = text(&t["refreshToken"]);
            if a.access.is_empty() {
                return Err((
                    400,
                    "accessToken is missing or empty in claudeAiOauth",
                    "missing_access_token",
                ));
            }
            if a.refresh.is_empty() {
                return Err((
                    400,
                    "refreshToken is missing or empty in claudeAiOauth",
                    "missing_refresh_token",
                ));
            }
            a.expires = time(&t["expiresAt"]);
            for field in [
                "accountUUID",
                "organizationUUID",
                "organizationName",
                "organizationType",
                "rateLimitTier",
                "subscriptionType",
                "bootstrapEmail",
            ] {
                a.data[field] = json!(t[field].as_str());
            }
            a.data["scopes"] = json!(
                t["scopes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
            );
            a.data["cliUserID"] = json!(keys::secret::fingerprint(&Uuid::new_v4().to_string()));
            if a.email.is_empty() && !overwrite {
                return Err((
                    409,
                    "Could not verify the account identity (bootstrap failed and no email/accountUUID available). Pass overwriteExisting: true to import anyway.",
                    "identity_unverified",
                ));
            }
        }
        _ => {
            let t = if d["token"].is_object() {
                &d["token"]
            } else {
                d
            };
            a.access = text(&t["access_token"]);
            a.refresh = text(&t["refresh_token"]);
            if a.access.is_empty() {
                return Err((
                    400,
                    "access_token is missing or empty in the agy token file",
                    "missing_access_token",
                ));
            }
            if a.refresh.is_empty() {
                return Err((
                    400,
                    "refresh_token is missing or empty in the agy token file",
                    "missing_refresh_token",
                ));
            }
            a.data = json!({"autoSync":true,"clientProfile":"cli","tokenType":t["token_type"].as_str().unwrap_or("Bearer"),"authMethod":t["auth_method"].as_str(),"oauthClient":"builtin","projectId":t["project_id"].as_str().or(d["project_id"].as_str()),"tier":t["tier"].as_str().unwrap_or("legacy-tier"),"importedAt":now()});
            a.expires = time(&t["expiry"])
                .or_else(|| time(&t["expiry_date"]))
                .or_else(|| time(&t["expires_at"]));
            if a.email.is_empty() && !overwrite {
                return Err((
                    409,
                    "Could not verify the account email from the agy token (no userinfo). Pass overwriteExisting: true to import without email verification.",
                    "identity_unverified",
                ));
            }
        }
    }
    a.name = first(&e["name"], &e["email"]).to_owned();
    if a.name.is_empty() {
        a.name = format!("{p} (imported)")
    }
    Ok(a)
}

fn duplicate(db: &Connection, a: &Account) -> Result<Option<String>> {
    Ok(if a.provider == "codex" {
        db.query_row("SELECT id FROM provider_connections WHERE provider='codex' AND auth_type='oauth' AND json_valid(provider_specific_data) AND json_extract(provider_specific_data,'$.workspaceId')=?1 AND (?2 IS NULL OR json_extract(provider_specific_data,'$.chatgptUserId')=?2) LIMIT 1",params![a.data["workspaceId"].as_str(),a.data["chatgptUserId"].as_str()],|r|r.get(0)).optional()?
    } else {
        db.query_row("SELECT id FROM provider_connections WHERE provider=? AND auth_type='oauth' AND email<>'' AND email=? COLLATE NOCASE LIMIT 1",params![a.provider,a.email],|r|r.get(0)).optional()?
    })
}
fn report(created: Vec<Value>, errors: Vec<Value>) -> Result<Response> {
    ok(
        json!({"success":created.len(),"failed":errors.len(),"total":created.len()+errors.len(),"created":created,"errors":errors}),
    )
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "oauth/trae/authorize-state" => {
            let state = Uuid::new_v4().to_string();
            let ts = Utc::now().timestamp();
            db.execute("DELETE FROM key_value WHERE namespace='trae_login' AND (CAST(value AS INTEGER)<=?1 OR key NOT IN (SELECT key FROM key_value WHERE namespace='trae_login' ORDER BY rowid DESC LIMIT 99))",[ts])?;
            put(db, "trae_login", &state, &json!(ts + 900))?;
            return ok(json!({"state":state}));
        }
        "oauth/trae/import" => {
            if i.m == Method::GET {
                return ok(CATALOG["trae"].clone());
            }
            let access = i.text("accessToken");
            if access.is_empty() {
                return fail(400, "Cloud-IDE-JWT access token is required");
            }
            let mut data = json!({"scope":"marscode-us","tenant":"marscode","region":"US-East","appLanguage":"en","appVersion":"1.0.0.1229","userRegion":"US","userIdentity":"Free","authMethod":"imported","webId":"","bizUserId":"","userUniqueId":""});
            for k in [
                "scope",
                "tenant",
                "region",
                "userRegion",
                "userTimezone",
                "webId",
                "bizUserId",
                "userUniqueId",
            ] {
                if !i.text(k).is_empty() {
                    data[k] = json!(i.text(k))
                }
            }
            data["aiRegion"] = data["region"].clone();
            let c = Account {
                provider: "trae",
                kind: "oauth",
                name: "Trae".into(),
                access,
                data,
                expires: Some((Utc::now() + chrono::Duration::days(14)).to_rfc3339()),
                test: "active",
                ..Default::default()
            }
            .save(db, &i.app, None)?;
            return ok(json!({"success":true,"connection":{"id":c["id"],"provider":"trae"}}));
        }
        "providers/zed/manual-import" => {
            let provider = i.text("provider");
            let key = i.text("token");
            let label = i.text("label");
            if !(1..=64).contains(&provider.len())
                || !(1..=512).contains(&key.len())
                || label.len() > 128
            {
                return status(
                    400,
                    relay::error_body(400, "Validation failed: Invalid provider, token or label"),
                );
            }
            let c = Account {
                provider,
                kind: "apikey",
                key,
                name: if label.is_empty() {
                    format!("Zed Manual Import ({provider})")
                } else {
                    label.into()
                },
                test: "unknown",
                ..Default::default()
            }
            .save(db, &i.app, None)?;
            return ok(json!({"success":true,"connectionId":c["id"],"provider":provider}));
        }
        _ => {}
    }
    let p = i
        .path()
        .split('/')
        .nth(1)
        .unwrap()
        .trim_end_matches("-auth");
    let many = i.path().ends_with("-bulk");
    let overwrite = i.v["overwriteExisting"] == true;
    let entries = if many {
        let Some(es) = i.v["entries"]
            .as_array()
            .filter(|a| (1..=50).contains(&a.len()))
        else {
            return fail(400, "Expected 1 to 50 entries");
        };
        es.as_slice()
    } else {
        std::slice::from_ref(&i.v)
    };
    let (mut created, mut errors) = (vec![], vec![]);
    for (index, e) in entries.iter().enumerate() {
        let source = &e["source"];
        let tmp;
        let doc = if many {
            &e["json"]
        } else {
            match text(&source["kind"]) {
                "json" => &source["json"],
                "text" if text(&source["text"]).len() <= 256 * 1024 => {
                    let Ok(v) = serde_json::from_str(text(&source["text"])) else {
                        return status(
                            400,
                            json!({"error":"Could not parse the content as JSON","code":"invalid_json"}),
                        );
                    };
                    tmp = v;
                    &tmp
                }
                _ => return fail(400, "Invalid source"),
            }
        };
        let mut item = parse(p, doc, e, overwrite);
        let mut prior = None;
        if let Ok(a) = &item {
            prior = duplicate(db, a)?;
            if prior.is_some() && !overwrite {
                item = Err((
                    409,
                    match p {
                        "codex" => {
                            "A Codex connection for this account already exists. Pass overwriteExisting: true to replace it."
                        }
                        "agy" => {
                            "An Antigravity CLI connection for this account already exists. Pass overwriteExisting: true to replace it."
                        }
                        _ => {
                            "A Claude connection for this account already exists. Pass overwriteExisting: true to replace it."
                        }
                    },
                    "duplicate_account",
                ))
            }
        }
        match item {
            Err((n, message, code)) => {
                if !many {
                    return status(n, json!({"error":message,"code":code}));
                }
                errors.push(json!({"index":index,"name":e["name"],"message":message}))
            }
            Ok(mut a) => {
                let new = prior.is_none();
                if new {
                    a.priority = db.query_row(
                        "SELECT count(*)+1 FROM provider_connections WHERE provider=?",
                        [p],
                        |r| r.get(0),
                    )?;
                }
                if p=="claude" && let Some(id)=&prior && let Some(existing)=db.query_row("SELECT json_extract(provider_specific_data,'$.cliUserID') FROM provider_connections WHERE id=?",[id],|r|r.get::<_,Option<String>>(0))?{
                    a.data["cliUserID"]=json!(existing);
                }
                let c = a.save(db, &i.app, prior)?;
                let c = public_import(db, c, &a.data, !new)?;
                if !many {
                    return ok(json!({"created":new,"connection":c}));
                }
                created.push(c)
            }
        }
    }
    report(created, errors)
}
async fn bulk(State(app): State<App>, h: HeaderMap, uri: Uri, b: Bytes) -> Response {
    if !auth::valid(&app, &h) {
        return management::denied(StatusCode::UNAUTHORIZED, "Authentication required");
    }
    let Ok(v) = serde_json::from_slice::<Value>(&b) else {
        return fail(400, "Invalid JSON body").unwrap();
    };
    let Some(es) = v["entries"]
        .as_array()
        .filter(|a| (1..=200).contains(&a.len()))
    else {
        return fail(400, "Expected 1 to 200 entries").unwrap();
    };
    let single = uri.path().ends_with("/bulk");
    let mut batch = vec![];
    for e in es {
        let p = text(if single {
            &v["provider"]
        } else {
            &e["provider"]
        });
        if !(1..=100).contains(&p.len())
            || !(1..=200).contains(&text(&e["name"]).len())
            || text(&e["apiKey"]).is_empty()
        {
            return fail(400, "Missing provider, name or apiKey").unwrap();
        }
        let test = if v["validateKeys"] == true {
            let payload = json!({"provider":p,"apiKey":e["apiKey"]});
            let res = crate::providers::probe(
                State(app.clone()),
                Uri::from_static("/api/providers/validate"),
                payload.to_string().into(),
            )
            .await;
            let body = axum::body::to_bytes(res.into_body(), 65536)
                .await
                .unwrap_or_default();
            if serde_json::from_slice::<Value>(&body).is_ok_and(|r| r["valid"] == true) {
                "active"
            } else {
                "failed"
            }
        } else {
            "unknown"
        };
        batch.push((p.to_owned(), e.clone(), test))
    }
    let ctx = app.clone();
    match app.store.run(move |db| {
            let tx = db.unchecked_transaction()?;
            let mut created = vec![];
            let mut errors = vec![];
            for (index, (p, e, test)) in batch.iter().enumerate() {
                let mut data = json!({});
                for k in ["accountId", "region", "projectId", "prefix", "apiType"] {
                    if let Some(s) = e[k].as_str().or(v["providerSpecificData"][k].as_str()) {
                        data[k] = json!(s)
                    }
                }
                let base = text(&e["name"]);
                let mut name = base.to_owned();
                let mut n = 2;
                while tx.query_row("SELECT EXISTS(SELECT 1 FROM provider_connections WHERE provider=? AND name=? COLLATE NOCASE)",params![p,name],|r|r.get::<_,bool>(0))?{name=format!("{base} {n}");n+=1}
                let a = Account {
                    provider: p,
                    kind: "apikey",
                    name,
                    key: text(&e["apiKey"]),
                    data,
                    priority: e["priority"]
                        .as_i64()
                        .or(v["priority"].as_i64())
                        .unwrap_or(1)
                        .clamp(1, 100),
                    global: v["globalPriority"].as_i64(),
                    test,
                    ..Default::default()
                };
                tx.execute_batch("SAVEPOINT import_entry")?;
                match a.save(&tx, &ctx, None) {
                    Ok(c) => created.push(c),
                    Err(_) => {
                        tx.execute_batch("ROLLBACK TO import_entry")?;
                        errors.push(json!({"index":index,"name":base,"provider":p,"message":"Failed to create connection"}))
                    }
                }
                tx.execute_batch("RELEASE import_entry")?;
            }
            tx.commit()?;
            report(created, errors)
    }).await{Ok(r)=>r,Err(e)=>internal(e)}
}

async fn callback(State(app): State<App>, Query(q): Query<Params>) -> Response {
    let state = q.get("loginTraceID").cloned().unwrap_or_default();
    let mut msg = json!({"type":"trae-oauth-callback","success":false,"loginTraceId":state});
    let ctx = app.clone();
    let result = app.store.run(move |db| {
            let Some(raw) = q.get("userJwt") else {
                return Ok(Err("Missing userJwt in callback"));
            };
            let Ok(jwt) = serde_json::from_str::<Value>(raw) else {
                return Ok(Err("Malformed userJwt payload"));
            };
            let access = text(&jwt["Token"]);
            if access.is_empty() {
                return Ok(Err("userJwt.Token missing"));
            }
            let host = q
                .get("host")
                .map_or("https://api-us-east.trae.ai", String::as_str);
            let Some(host) = reqwest::Url::parse(host).ok().filter(|u| {
                u.scheme() == "https"
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.port().is_none()
                    && u.host_str()
                        .is_some_and(|d| d == "trae.ai" || d.ends_with(".trae.ai"))
            }) else {
                return Ok(Err("Unexpected Trae API host in callback"));
            };
            let info = q
                .get("userInfo")
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_default();
            let id = text(&info["UserID"]);
            let region = info["Region"].as_str().unwrap_or("US-East");
            let data = json!({"userId":id,"tenantId":text(&info["TenantID"]),"bizUserId":id,"webId":id,"userUniqueId":id,"region":region,"aiRegion":info["AIRegion"].as_str().unwrap_or(region),"scope":"marscode-us","tenant":"marscode","host":host.origin().ascii_serialization(),"clientId":jwt["ClientID"].as_str().unwrap_or("en1oxy7wnw8j9n"),"screenName":info["ScreenName"],"authMethod":"oauth_callback","refreshExpireAt":jwt["RefreshExpireAt"],"userRegion":info["UserRegion"],"userTimezone":info["Timezone"]});
            let tx = db.unchecked_transaction()?;
            if tx.execute(
                "DELETE FROM key_value WHERE namespace='trae_login' AND key=? AND CAST(value AS INTEGER)>?",
                params![state, Utc::now().timestamp()],
            )? != 1
            {
                return Ok(Err("Unknown or expired login request"));
            }
            let c = Account {
                provider: "trae",
                kind: "oauth",
                name: info["ScreenName"].as_str().unwrap_or("Trae").into(),
                email: text(&info["NonPlainTextEmail"]),
                access,
                refresh: jwt["RefreshToken"]
                    .as_str()
                    .or_else(|| q.get("refreshToken").map(String::as_str))
                    .unwrap_or_default(),
                data,
                expires: time(&jwt["TokenExpireAt"]),
                test: "active",
                ..Default::default()
            }
            .save(&tx, &ctx, None)?;
            tx.commit()?;
            Ok(Ok(c["id"].clone()))
    }).await;
    match result {
        Ok(Ok(id)) => {
            msg["success"] = true.into();
            msg["connectionId"] = id
        }
        Ok(Err(e)) => msg["error"] = json!(e),
        Err(_) => msg["error"] = json!("Could not save the connection"),
    }
    let payload = msg.to_string().replace('<', "\\u003c");
    ([("cache-control","no-store"),("referrer-policy","no-referrer")],axum::response::Html(format!(r#"<!doctype html><title>Trae</title><body><script>const msg={payload};document.body.textContent=msg.success?'Trae connected. You can close this window.':msg.error;if(window.opener){{const u=new URL(location.origin);window.opener.postMessage(msg,u.origin);if(['localhost','127.0.0.1'].includes(u.hostname)){{u.hostname=u.hostname==='localhost'?'127.0.0.1':'localhost';window.opener.postMessage(msg,u.origin)}}window.close()}}</script>"#))).into_response()
}
