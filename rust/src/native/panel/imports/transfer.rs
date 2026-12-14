//! Operator-initiated transfer of selected connections. The only wire format is an
//! authenticated, passphrase-encrypted archive. Derive keys outside the SQLite worker.
use super::*;
use aes_gcm::{
    Aes256Gcm, KeyInit,
    aead::{Aead, Payload},
};
use anyhow::ensure;
use base64::engine::general_purpose::STANDARD;
use tokio::sync::Semaphore;
const FORMAT: &str = "omniroute-provider-transfer";
const AAD: &[u8] = b"omniroute-provider-transfer:v1";
static KDF: Semaphore = Semaphore::const_new(2);
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/settings/transfer/export", post(handle))
        .route("/api/settings/transfer/import", post(handle))
        .route("/api/settings/transfer/preview", post(handle))
}
fn cipher(pass: &str, salt: &[u8], n: u64) -> Result<Aes256Gcm> {
    ensure!(
        matches!(n, 16384 | 32768 | 65536) && salt.len() == 16,
        "Invalid transfer parameters"
    );
    let mut key = [0u8; 32];
    let normalized = icu_normalizer::ComposingNormalizer::new_nfc().normalize(pass);
    scrypt::scrypt(
        normalized.as_bytes(),
        salt,
        &scrypt::Params::new(n.ilog2() as u8, 8, 1, 32).unwrap(),
        &mut key,
    )
    .map_err(|_| anyhow::anyhow!("Key derivation failed"))?;
    Ok(Aes256Gcm::new((&key).into()))
}
fn seal(data: &Value, pass: &str) -> Result<Value> {
    let salt = rand::random::<[u8; 16]>();
    let iv = rand::random::<[u8; 12]>();
    let n = 32768;
    let raw = serde_json::to_vec(data)?;
    ensure!(raw.len() <= 15 * 1024 * 1024, "Transfer too large");
    let bytes = cipher(pass, &salt, n)?
        .encrypt(
            (&iv).into(),
            Payload {
                msg: &raw,
                aad: AAD,
            },
        )
        .map_err(|_| anyhow::anyhow!("Encryption failed"))?;
    let (data, tag) = bytes.split_at(bytes.len() - 16);
    Ok(
        json!({"alg":"aes-256-gcm","kdf":"scrypt","n":n,"r":8,"p":1,"salt":STANDARD.encode(salt),"iv":STANDARD.encode(iv),"tag":STANDARD.encode(tag),"data":STANDARD.encode(data)}),
    )
}
fn open(bundle: &Value, pass: &str) -> Result<Value> {
    let s = &bundle["sealed"];
    ensure!(
        bundle["format"] == FORMAT
            && bundle["version"] == 1
            && s["alg"] == "aes-256-gcm"
            && s["kdf"] == "scrypt"
            && s["r"] == 8
            && s["p"] == 1,
        "Invalid transfer file"
    );
    let decode = |key: &str| STANDARD.decode(text(&s[key]));
    let iv = decode("iv")?;
    let tag = decode("tag")?;
    let mut data = decode("data")?;
    ensure!(
        iv.len() == 12 && tag.len() == 16 && data.len() <= 15 * 1024 * 1024,
        "Invalid transfer size"
    );
    data.extend(tag);
    let key = cipher(pass, &decode("salt")?, s["n"].as_u64().unwrap_or_default())?;
    let raw = key
        .decrypt(
            iv.as_slice().into(),
            Payload {
                msg: &data,
                aad: AAD,
            },
        )
        .map_err(|_| anyhow::anyhow!("Invalid transfer file or passphrase"))?;
    Ok(serde_json::from_slice(&raw)?)
}
async fn handle(State(app): State<App>, req: Request) -> Response {
    if !auth::valid(&app, req.headers()) {
        return login::unauthorized();
    }
    let path = req.uri().path().to_owned();
    let Ok(body) = axum::body::to_bytes(req.into_body(), 21 * 1024 * 1024).await else {
        return fail(413, "Transfer too large").unwrap();
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return status(400, json!({"error":{"message":"Invalid JSON body"}})).unwrap();
    };
    let Ok(permit) = KDF.try_acquire() else {
        return fail(429, "Transfer busy").unwrap();
    };
    let pass = v["passphrase"].as_str().unwrap_or_default().to_owned();
    if !(1..=1024).contains(&pass.encode_utf16().count()) {
        return fail(400, "Invalid passphrase length").unwrap();
    }
    let mut response = if path.ends_with("/export") {
        if v["acknowledgeCredentialExport"] != true || pass.encode_utf16().count() < 12 {
            return fail(
                400,
                "Export acknowledgement and passphrase of at least 12 characters required",
            )
            .unwrap();
        }
        let Some(ids) = v["connectionIds"].as_array().filter(|a| {
            (1..=1000).contains(&a.len()) && a.iter().all(|v| (1..=200).contains(&text(v).len()))
        }) else {
            return fail(400, "Select at least one provider account").unwrap();
        };
        let ids = ids.clone();
        let ctx = app.clone();
        let data = app.store.run(move |db| export(db, &ctx, &ids)).await;
        let Ok(data) = data else {
            return fail(400, "Could not export the selected accounts").unwrap();
        };
        let count = |k: &str| data[k].as_array().unwrap().len();
        let summary = json!({"providerConnections":count("providerConnections"),"providerNodes":count("providerNodes")});
        let Ok(Ok(sealed)) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            seal(&data, &pass)
        })
        .await
        else {
            return fail(400, "Could not seal transfer file").unwrap();
        };
        let ts = now();
        let name = format!(
            "attachment; filename=\"omniroute-provider-transfer-{}.json\"",
            ts.replace([':', '.'], "-")
        );
        ([(header::CONTENT_DISPOSITION,name)],Json(json!({"format":FORMAT,"version":1,"exportedAt":ts,"summary":summary,"sealed":sealed}))).into_response()
    } else {
        let decisions = v.get("decisions").cloned().unwrap_or(json!({}));
        let Ok(Ok(payload)) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            open(&v["bundle"], &pass)
        })
        .await
        else {
            return fail(400, "Invalid transfer file or passphrase").unwrap();
        };
        let ctx = app.clone();
        app.store
            .run(move |db| plan(db, &ctx, &payload, &decisions, path.ends_with("/import")))
            .await
            .unwrap_or_else(|_| fail(400, "Could not process transfer file").unwrap())
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
fn connection(db: &Connection, app: &App, id: &str) -> Result<Value> {
    let mut v=db.query_row("SELECT id source_id,provider,auth_type,name,display_name,email,default_model,expires_at,token_expires_at,provider_specific_data,api_key,access_token,refresh_token,id_token FROM provider_connections WHERE id=?",[id],|r|{
 let mut v=admin::row_value(r,false)?;
 for (field,column) in [("apiKey","api_key"),("accessToken","access_token"),("refreshToken","refresh_token"),("idToken","id_token")]{
 if let Some(raw)=r.get::<_,Option<String>>(column)?{v[field]=json!(raw)}
 }
 Ok(v)
 })?;
    for field in ["apiKey", "accessToken", "refreshToken", "idToken"] {
        if let Some(raw) = v[field].as_str() {
            v[field] = json!(app.shared.as_ref().unwrap().decode(raw.into())?)
        }
    }
    Ok(v)
}
fn node(db: &Connection, id: &str, prefix: &str) -> Result<Option<Value>> {
    Ok(db.query_row("SELECT id source_id,type,name,prefix,api_type,base_url,chat_path,models_path FROM provider_nodes WHERE id=?1 OR (prefix=?2 AND ?2!='') ORDER BY id=?1 DESC LIMIT 1",params![id,prefix],|r|admin::row_value(r,false)).optional()?)
}
fn export(db: &Connection, app: &App, ids: &[Value]) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let mut nodes = BTreeMap::new();
    let mut items = vec![];
    let mut unique = BTreeSet::new();
    for id in ids {
        if !unique.insert(text(id)) {
            continue;
        }
        let v = connection(&tx, app, text(id))?;
        let provider = text(&v["provider"]);
        if let Some(n) = node(&tx, provider, "")? {
            nodes.insert(provider.to_owned(), n);
        }
        items.push(v)
    }
    tx.execute("INSERT INTO audit_log(action,target,resource_type,details) VALUES('provider.credentials.exported','provider-transfer','provider_credentials',?)",[json!({"via":"transfer","connectionIds":ids}).to_string()])?;
    tx.commit()?;
    Ok(json!({"providerConnections":items,"providerNodes":nodes.into_values().collect::<Vec<_>>()}))
}
fn same(a: &Value, b: &Value) -> bool {
    let portable = |v: &Value| {
        let mut v = v.clone();
        v.as_object_mut().unwrap().remove("sourceId");
        v
    };
    portable(a) == portable(b)
}
fn find(db: &Connection, app: &App, v: &Value, p: &str) -> Result<Option<Value>> {
    let kind = text(&v["authType"]);
    let email = text(&v["email"]);
    let name = text(&v["name"]);
    let candidates = rows(
        db,
        "SELECT id FROM provider_connections WHERE provider=? AND auth_type=? AND (id=? OR (email=? COLLATE NOCASE AND ?!='') OR (name=? AND ?!='')) ORDER BY id=? DESC",
        params![
            p,
            kind,
            text(&v["sourceId"]),
            email,
            email,
            name,
            name,
            text(&v["sourceId"])
        ],
    )?;
    for c in candidates {
        let target = connection(db, app, text(&c["id"]))?;
        if [
            "workspaceId",
            "chatgptUserId",
            "organizationUUID",
            "profileArn",
            "username",
        ]
        .iter()
        .all(|field| target["providerSpecificData"][field] == v["providerSpecificData"][field])
        {
            return Ok(Some(target));
        }
    }
    Ok(None)
}
fn write_node(db: &Connection, id: &str, v: &Value) -> Result<()> {
    let base = reqwest::Url::parse(text(&v["baseUrl"]))?;
    ensure!(
        matches!(base.scheme(), "http" | "https")
            && base.username().is_empty()
            && base.password().is_none()
            && crate::config::valid_name(text(&v["prefix"]))
            && ["chatPath", "modelsPath"]
                .iter()
                .all(|k| text(&v[*k]).is_empty() || crate::config::valid_path(text(&v[*k]))),
        "Invalid provider node"
    );
    db.execute("INSERT INTO provider_nodes(id,type,name,prefix,api_type,base_url,chat_path,models_path,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)",params![id,text(&v["type"]),text(&v["name"]),text(&v["prefix"]),v["apiType"].as_str(),base.as_str(),v["chatPath"].as_str(),v["modelsPath"].as_str(),now()])?;
    Ok(())
}

fn write_connection(
    db: &Connection,
    app: &App,
    provider: &str,
    v: &Value,
    target: Option<String>,
) -> Result<()> {
    let a = Account {
        provider,
        kind: text(&v["authType"]),
        name: text(&v["name"]).to_owned(),
        email: text(&v["email"]),
        key: text(&v["apiKey"]),
        access: text(&v["accessToken"]),
        refresh: text(&v["refreshToken"]),
        identity: text(&v["idToken"]),
        expires: time(&v["expiresAt"]),
        test: "unknown",
        data: v["providerSpecificData"]
            .as_object()
            .map(|m| Value::Object(m.clone()))
            .unwrap_or_else(|| json!({})),
        ..Default::default()
    };
    ensure!(
        !a.key.is_empty() || !a.access.is_empty() || !a.refresh.is_empty(),
        "No credential in transfer"
    );
    let saved = a.save(db, app, target)?;
    db.execute("UPDATE provider_connections SET display_name=?,default_model=?,token_expires_at=coalesce(?,expires_at),provider_specific_data=? WHERE id=?",params![v["displayName"].as_str(),v["defaultModel"].as_str(),v["tokenExpiresAt"].as_str(),a.data.to_string(),text(&saved["id"])])?;
    Ok(())
}
fn plan(
    db: &Connection,
    app: &App,
    payload: &Value,
    decisions: &Value,
    apply: bool,
) -> Result<Response> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let mut counts = json!({"new":0,"identical":0,"conflict":0,"unsupported":0});
    let mut applied = json!({"providerConnections":0,"providerNodes":0,"skipped":0});
    let mut plan = json!({"format":FORMAT,"version":1,"summary":{"deletions":0}});
    let mut items = vec![];
    let mut keys = BTreeSet::new();
    let mut mapped = BTreeMap::new();
    for (kind, field) in [
        ("node", "providerNodes"),
        ("connection", "providerConnections"),
    ] {
        let is_node = kind == "node";
        let Some(list) = payload[field].as_array().filter(|a| a.len() <= 1000) else {
            return fail(400, "Invalid archive contents");
        };
        let mut preview = vec![];
        for original in list {
            let mut v = original.clone();
            let id = text(&original["sourceId"]);
            let key = format!("{kind}:{id}");
            if !(1..=200).contains(&id.len()) || !keys.insert(key.clone()) {
                return fail(400, "Invalid or duplicate item");
            }
            let mut provider = if is_node {
                id.to_owned()
            } else {
                text(&v["provider"]).to_owned()
            };
            let (supported, target) = if is_node {
                let kind = text(&v["type"]);
                let supported = matches!(kind, "openai-compatible" | "anthropic-compatible")
                    && id.starts_with(&format!("{kind}-"))
                    && crate::config::valid_name(id)
                    && !text(&v["name"]).is_empty();
                (supported, node(&tx, id, text(&v["prefix"]))?)
            } else {
                if let Some(mapped_id) = mapped.get(&provider) {
                    provider = String::clone(mapped_id);
                    v["provider"] = json!(provider)
                }
                let supported = matches!(text(&v["authType"]), "apikey" | "oauth" | "access_token")
                    && (crate::config::known_provider(&provider)
                        || matches!(
                            provider.as_str(),
                            "codex" | "kiro" | "claude" | "antigravity" | "agy"
                        )
                        || node(&tx, &provider, "")?.is_some()
                        || (!apply && mapped.contains_key(&provider)));
                (
                    supported,
                    if supported {
                        find(&tx, app, &v, &provider)?
                    } else {
                        None
                    },
                )
            };
            let target_id = target.as_ref().map(|t| text(&t["sourceId"]).to_owned());
            let state = if !supported {
                "unsupported"
            } else if let Some(t) = &target {
                if same(t, &v) { "identical" } else { "conflict" }
            } else {
                "new"
            };
            let actions = match state {
                "new" => vec!["add", "skip"],
                "unsupported" => vec!["skip"],
                _ if is_node => vec!["skip"],
                _ => vec!["skip", "replace"],
            };
            let recommended = actions[0];
            let label = first(&v["name"], &v["email"]);
            preview.push(json!({"key":key,"kind":kind,"sourceId":id,"targetId":target_id,"provider":provider,"authType":v["authType"],"label":if label.is_empty(){&provider}else{label},"email":v["email"],"status":state,"actions":actions,"recommended":recommended}));
            counts[state] = json!(counts[state].as_u64().unwrap() + 1);
            let decision = decisions.get(&key).map_or(recommended, text);
            if !actions.contains(&decision) {
                return fail(400, "Invalid transfer decision");
            }
            if is_node && supported && (target_id.is_some() || decision == "add") {
                mapped.insert(
                    id.to_owned(),
                    target_id.clone().unwrap_or_else(|| id.to_owned()),
                );
            }
            if !apply {
                continue;
            }
            let outcome = match decision {
                "skip" => "skipped",
                "add" if is_node => {
                    write_node(&tx, id, &v)?;
                    "added"
                }
                _ => {
                    write_connection(&tx, app, &provider, &v, target_id)?;
                    if decision == "add" {
                        "added"
                    } else {
                        "replaced"
                    }
                }
            };
            let group = if outcome == "skipped" {
                "skipped"
            } else {
                field
            };
            applied[group] = json!(applied[group].as_u64().unwrap() + 1);
            items.push(json!({"key":key,"outcome":outcome}));
        }
        plan["summary"][field] = json!(preview.len());
        plan[field] = Value::Array(preview);
    }
    if !apply {
        plan["summary"]["counts"] = counts;
        return ok(plan);
    }
    if decisions
        .as_object()
        .is_none_or(|d| d.keys().any(|k| !keys.contains(k)))
    {
        return fail(400, "Unknown transfer item");
    }
    tx.commit()?;
    ok(json!({"success":true,"applied":applied,"deletions":0,"items":items}))
}
