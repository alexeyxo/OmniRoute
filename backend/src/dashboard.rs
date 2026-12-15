use crate::{
    config::dashboard_provider,
    routing::{Combo, Routes},
};
use aes_gcm::{
    AesGcm, KeyInit,
    aead::{Aead, consts::U16},
    aes::Aes256,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone)]
pub struct Snapshot {
    pub default_catalog: bool,
    pub reasoning: Vec<Value>,
    pub capabilities: BTreeMap<String, Value>,
    pub filters: BTreeMap<String, Value>,
    pub settings: BTreeMap<String, Value>,
    pub fallbacks: BTreeMap<String, Vec<String>>,
    pub mappings: Vec<(String, String)>,
    pub routes: Routes,
    pub combos: Vec<Combo>,
}
pub static DEPRECATIONS: std::sync::LazyLock<BTreeMap<String, String>> =
    std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../assets/model-deprecations.json")).unwrap()
    });
pub struct Secrets(Option<[u8; 32]>);
impl Secrets {
    pub(crate) fn enabled(&self) -> bool {
        self.0.is_some()
    }
    pub fn new(password: Option<String>) -> Result<Self> {
        let Some(password) = password.filter(|p| !p.is_empty()) else {
            return Ok(Self(None));
        };
        let mut key = [0u8; 32];
        scrypt::scrypt(
            password.as_bytes(),
            b"omniroute-field-encryption-v1",
            &scrypt::Params::new(14, 8, 1, 32).unwrap(),
            &mut key,
        )
        .map_err(|_| anyhow::anyhow!("Key derivation failed"))?;
        Ok(Self(Some(key)))
    }
    pub fn encode(&self, text: &str) -> Result<String> {
        let Some(key) = &self.0 else {
            return Ok(text.to_owned());
        };
        let nonce = rand::random::<[u8; 16]>();
        let cipher = AesGcm::<Aes256, U16>::new(key.into());
        let encrypted = cipher
            .encrypt((&nonce).into(), text.as_bytes())
            .map_err(|_| anyhow::anyhow!("Cannot encrypt provider key"))?;
        let (bytes, tag) = encrypted.split_at(encrypted.len() - 16);
        Ok(format!(
            "enc:v1:{}:{}:{}",
            hex::encode(nonce),
            hex::encode(bytes),
            hex::encode(tag)
        ))
    }
    pub fn decode(&self, text: String) -> Result<String> {
        let Some(data) = text.strip_prefix("enc:v1:") else {
            return Ok(text);
        };
        let key = self
            .0
            .as_ref()
            .context("STORAGE_ENCRYPTION_KEY is required")?;
        let parts: Vec<_> = data.split(':').collect();
        ensure!(
            parts.len() == 3 && parts[0].len() == 32 && parts[2].len() == 32,
            "Invalid encrypted field"
        );
        let nonce = hex::decode(parts[0])?;
        let bytes = hex::decode(format!("{}{}", parts[1], parts[2]))?;
        let cipher = AesGcm::<Aes256, U16>::new(key.into());
        let plain = cipher
            .decrypt(nonce.as_slice().into(), bytes.as_ref())
            .map_err(|_| anyhow::anyhow!("Provider key could not be decrypted"))?;
        Ok(String::from_utf8(plain)?)
    }
}
pub fn values(db: &Connection, ns: &str) -> Result<BTreeMap<String, Value>> {
    let mut stmt = db.prepare_cached("SELECT key,value FROM key_value WHERE namespace=?")?;
    let rows = stmt.query_map([ns], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    rows.map(|r| {
        let (k, v) = r?;
        Ok((k, serde_json::from_str(&v)?))
    })
    .collect()
}
pub fn combo_rows(db: &Connection) -> Result<Vec<Value>> {
    let mut stmt = db
        .prepare_cached("SELECT data,sort_order,id,context_cache_protection FROM combos ORDER BY sort_order,name COLLATE NOCASE")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<i64>>(3)?,
        ))
    })?;
    rows.map(|r| {
        let (s, i, id, protected) = r?;
        let mut c: Value = serde_json::from_str(&s)?;
        c["id"] = json!(id);
        if protected == Some(1) {
            c["context_cache_protection"] = json!(true);
        }
        c["sortOrder"] = json!(i);
        Ok(c)
    })
    .collect()
}

pub fn load(db: &Connection, secrets: &Secrets, native: bool) -> Result<Snapshot> {
    let tx = db.unchecked_transaction()?;
    let mut combos = vec![];
    let max_entries = if native {
        crate::routing::MAX_EXPANDED_TARGETS
    } else {
        64
    };
    for row in combo_rows(&tx)? {
        match serde_json::from_value::<Combo>(row) {
            Ok(combo) if combo.models.len() <= max_entries => combos.push(combo),
            Ok(_) if !native => anyhow::bail!("Combo too large"),
            Err(e) if !native => return Err(e.into()),
            _ => continue,
        }
    }
    let mut aliases: BTreeMap<String, String> = values(&tx, "modelAliases")?
        .into_iter()
        .filter_map(|(k, v)| Some((k, v.as_str()?.to_owned())))
        .collect();
    let custom = values(&tx, "customModels")?;
    let synced = values(&tx, "syncedAvailableModels")?;
    let mut cc = BTreeMap::new();
    let mut cc_enabled = false;
    if native && !custom.is_empty() {
        cc = values(&tx, "ccDiscoveryAliases")?;
        cc_enabled=std::env::var("EXPOSE_CC_DISCOVERY_ALIASES").is_ok_and(|v|matches!(v.as_str(),"true"|"1"))
            ||tx.query_row("SELECT EXISTS(SELECT 1 FROM key_value WHERE namespace='feature_flags' AND key='EXPOSE_CC_DISCOVERY_ALIASES' AND value IN ('true','1'))",[],|r|r.get::<_,bool>(0))?;
    }
    let overrides = values(&tx, "modelCompatOverrides")?;
    let mut settings = values(&tx, "settings")?;
    if native && !settings.contains_key("payloadRules") {
        settings.insert("payloadRules".into(), crate::payload::file_config());
    }
    let reset =
        |kind: &str| crate::resilience::reset_ms(crate::resilience::profile(&settings, kind));
    let auto_protect = crate::pace::auto_enabled(&settings);
    let mut providers = vec![];
    let concurrency = if native {
        "c.max_concurrent,c.rate_limit_overrides_json"
    } else {
        "NULL,NULL"
    };
    let mut stmt=tx.prepare_cached(&format!("SELECT c.provider, CASE WHEN c.auth_type IN ('oauth','access_token') THEN c.access_token ELSE c.api_key END, n.prefix,n.base_url,n.type,n.chat_path,c.id,n.api_type,n.models_path,c.auth_type,c.rate_limit_protection,c.provider_specific_data,{concurrency} FROM provider_connections c
        LEFT JOIN provider_nodes n ON n.id=c.provider WHERE c.is_active=1 AND (c.auth_type='apikey' OR (?1 AND (c.auth_type='oauth' OR (c.provider='codex' AND c.auth_type='access_token')) AND c.provider IN ('claude','codex','kiro','qwen','kimi-coding','chatgpt') AND c.access_token IS NOT NULL AND (coalesce(c.expires_at,c.token_expires_at) IS NULL OR unixepoch(coalesce(c.expires_at,c.token_expires_at))>unixepoch())))
        AND NOT EXISTS(SELECT 1 FROM domain_circuit_breakers b WHERE b.name=c.id AND b.state='OPEN' AND b.last_failure_time>?4-CASE WHEN c.auth_type IN ('oauth','access_token') THEN ?2 ELSE ?3 END)
        AND (c.rate_limited_until IS NULL OR c.rate_limited_until='' OR
          COALESCE(round(unixepoch(c.rate_limited_until,'subsec')*1000),CAST(c.rate_limited_until AS INTEGER)) <= ?4)
        ORDER BY c.priority,c.updated_at DESC"))?;
    let mut rows = stmt.query(rusqlite::params![
        native,
        reset("oauth"),
        reset("apikey"),
        chrono::Utc::now().timestamp_millis()
    ])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let raw = row.get::<_, Option<String>>(1)?.unwrap_or_default();
        let key = match secrets.decode(raw) {
            Ok(key) => key,
            Err(e) if native => {
                eprintln!("Skipping unreadable provider credential for {id}: {e}");
                continue;
            }
            Err(e) => return Err(e),
        };
        let oauth = matches!(row.get::<_, String>(9)?.as_str(), "oauth" | "access_token");
        if oauth && key.is_empty() {
            continue;
        }
        let chat_path = row.get::<_, Option<String>>(5)?.filter(|s| !s.is_empty());
        let models_path = row.get::<_, Option<String>>(8)?.filter(|s| !s.is_empty());
        let responses_only = oauth && matches!(id.as_str(), "codex" | "chatgpt")
            || row.get::<_, Option<String>>(7)?.as_deref() == Some("responses");
        if !native && (chat_path.is_some() || responses_only) {
            continue;
        }
        if [&chat_path, &models_path]
            .into_iter()
            .flatten()
            .any(|path| !crate::config::valid_path(path))
        {
            continue;
        }
        let node = if let Some(prefix) = row.get::<_, Option<String>>(2)? {
            Some((prefix, row.get(3)?, row.get(4)?))
        } else {
            None
        };
        let connection_key = format!("{}:{}", id, row.get::<_, String>(6)?);
        let mut models: Vec<String> = custom
            .get(&id)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .chain(
                synced
                    .get(&connection_key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            )
            .filter_map(|m| m["id"].as_str().map(String::from))
            .collect();
        if oauth && id == "chatgpt" {
            let meta = row
                .get::<_, Option<String>>(11)?
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or_default();
            if meta["issuer"] != "https://auth.openai.com"
                || !meta["scopes"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|s| s == "chatgpt.tokens.use.direct"))
            {
                continue;
            }
            let key = format!("chatgpt:{}", row.get::<_, String>(6)?);
            let catalog = tx
                .query_row(
                    "SELECT value FROM key_value WHERE namespace='syncedAvailableModels' AND key=?",
                    [key],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or_default();
            models.extend(
                catalog
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m["id"].as_str().map(str::to_owned)),
            );
        }
        let custom_node = native && node.is_some();
        let built = if oauth {
            crate::oauth::provider(&id, &key, models)
        } else {
            dashboard_provider(id, key, node, models)
        };
        let Some(mut provider) = (match built {
            Ok(v) => v,
            Err(_) if native => continue,
            Err(e) => return Err(e),
        }) else {
            continue;
        };
        for source in [&overrides, &custom] {
            for item in source
                .get(&provider.id)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(model) = item["id"].as_str() {
                    provider.compat.insert(model.to_owned(), item.clone());
                }
            }
        }
        for (model, item) in &provider.compat {
            if item["isHidden"] == true {
                provider.models.remove(model);
            }
        }
        if custom_node && let Some(items) = custom.get(&provider.id).and_then(Value::as_array) {
            let mirror = cc
                .get(&format!("provider:{}", provider.id))
                .and_then(Value::as_bool)
                .unwrap_or(cc_enabled);
            for entry in items {
                if let Some(model) = entry["id"]
                    .as_str()
                    .filter(|m| provider.models.contains_key(*m))
                {
                    let enabled = cc
                        .get(&format!("model:{}/{model}", provider.id))
                        .and_then(Value::as_bool)
                        .unwrap_or(mirror);
                    provider.custom_listing.push((model.into(), enabled));
                }
            }
        }
        if oauth && provider.id == "kiro" {
            let meta: Value =
                serde_json::from_str(row.get::<_, Option<String>>(11)?.as_deref().unwrap_or("{}"))
                    .unwrap_or_default();
            provider.kiro_profile =
                Some(meta["profileArn"].as_str().unwrap_or_default().to_owned());
        }
        if provider.id == "openrouter" {
            provider.openrouter_preset = row
                .get::<_, Option<String>>(11)?
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| {
                    v["preset"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
        }
        provider.connection = Some(row.get(6)?);
        provider.max_concurrent = row.get(12)?;
        provider.limit_overrides = row
            .get::<_, Option<String>>(13)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        // The provider query already filters for active connections.
        provider.paced = crate::pace::protected(
            &provider.id,
            row.get::<_, Option<bool>>(10)?.unwrap_or(false),
            true,
            auto_protect,
        );
        provider.chat_path = chat_path;
        provider.models_path = models_path;
        provider.responses_only = responses_only;
        providers.push(provider)
    }
    let mappings=tx.prepare_cached("SELECT m.pattern,c.name FROM model_combo_mappings m JOIN combos c ON m.combo_id=c.id WHERE m.enabled=1 ORDER BY m.priority DESC,m.created_at")?
      .query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut fallbacks = BTreeMap::new();
    if tx.table_exists(None, "domain_fallback_chains")? {
        for row in crate::native::rows(&tx, "SELECT * FROM domain_fallback_chains", [])? {
            let items: Vec<Value> = serde_json::from_str(row["chain"].as_str().unwrap_or("[]"))?;
            let enabled = items
                .iter()
                .filter(|r| r["enabled"] != false)
                .filter_map(|r| r["provider"].as_str().map(String::from))
                .collect();
            fallbacks.insert(
                row["model"].as_str().unwrap_or_default().to_owned(),
                enabled,
            );
        }
    }

    if let Some(s) = settings.get("modelAliases").and_then(Value::as_str)
        && let Ok(m) = serde_json::from_str::<BTreeMap<String, String>>(s)
    {
        aliases.extend(m);
    }
    Ok(Snapshot {
        default_catalog:native && providers.is_empty() && custom.is_empty() && combos.is_empty() && !db.query_row("SELECT EXISTS(SELECT 1 FROM provider_connections) OR EXISTS(SELECT 1 FROM key_value WHERE namespace='modelCompatOverrides')",[],|r|r.get::<_,bool>(0))?,
        reasoning: if native {
            crate::reasoning::enabled(db)?
        } else {
            vec![]
        },
        capabilities: if native {
            crate::catalog::overrides::load(db)?
        } else {
            BTreeMap::new()
        },
        filters: values(db, "provider_param_filters")?,
        settings,
        fallbacks,
        mappings,
        routes: Routes {
            providers,
            aliases,
            default: None,
        },
        combos,
    })
}

/// Match only '*' and '?', treating the rest literally as in modelComboMappings.ts.
pub fn matches(pattern: &str, model: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let model: Vec<_> = model.to_lowercase().chars().collect();
    let mut matched = vec![false; model.len() + 1];
    matched[0] = true;
    for ch in pattern.chars() {
        if ch == '*' {
            for i in 1..=model.len() {
                matched[i] |= matched[i - 1]
            }
        } else {
            for i in (1..=model.len()).rev() {
                matched[i] = matched[i - 1] && (ch == '?' || ch == model[i - 1])
            }
            matched[0] = false;
        }
    }
    matched[model.len()]
}
impl Snapshot {
    pub fn mapped<'a>(&'a self, model: &'a str) -> &'a str {
        if self
            .combos
            .iter()
            .any(|c| c.name == model && !c.models.is_empty())
            || model.len() > 512
        {
            return model;
        }
        self.mappings
            .iter()
            .find(|(pattern, _)| matches(pattern, model))
            .map_or(model, |(_, combo)| combo)
    }
}

pub fn write_combo(
    db: &Connection,
    id: &str,
    method: &axum::http::Method,
    mut patch: Value,
) -> Result<axum::response::Response> {
    use axum::{
        Json,
        http::{Method, StatusCode},
        response::IntoResponse,
    };
    use rusqlite::{OptionalExtension, params};
    let tx = db.unchecked_transaction()?;
    let now: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
        r.get(0)
    })?;
    let mut status = StatusCode::OK;
    let response = if method == Method::POST && id == "reorder" {
        let Some(ids) = patch["comboIds"].as_array() else {
            return Ok(crate::bad("Missing comboIds"));
        };
        let mut rows = combo_rows(&tx)?;
        rows.sort_by_key(|c| ids.iter().position(|i| *i == c["id"]).unwrap_or(ids.len()));
        for (i, row) in rows.iter_mut().enumerate() {
            row["sortOrder"] = json!(i + 1);
            row["updatedAt"] = json!(now);
            tx.execute(
                "UPDATE combos SET sort_order=?,data=?,updated_at=? WHERE id=?",
                params![i + 1, row.to_string(), now, row["id"].as_str()],
            )?;
        }
        json!({"combos":rows})
    } else if method == Method::DELETE {
        if tx.execute("DELETE FROM combos WHERE id=?", [id])? == 0 {
            return Ok(crate::admin::missing());
        }
        json!({"success":true})
    } else {
        if !patch.is_object() {
            return Ok(crate::bad("Expected a JSON object"));
        }
        let mut value = if method == Method::POST {
            status = StatusCode::CREATED;
            let order: i64 = tx.query_row(
                "SELECT COALESCE(MAX(sort_order),0)+1 FROM combos",
                [],
                |r| r.get(0),
            )?;
            json!({"id":uuid::Uuid::new_v4().to_string(),"createdAt":now,"sortOrder":order,"config":{},"strategy":"priority","models":[],"isHidden":false})
        } else {
            let Some(data) = tx
                .query_row("SELECT data FROM combos WHERE id=?", [id], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
            else {
                return Ok(crate::admin::missing());
            };
            serde_json::from_str(&data)?
        };
        for reserved in ["id", "createdAt", "updatedAt", "sortOrder"] {
            patch.as_object_mut().unwrap().remove(reserved);
        }
        value
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        value["updatedAt"] = json!(now);
        let valid = value["name"]
            .as_str()
            .is_some_and(|s| s.len() <= 100 && s.split('/').all(crate::config::valid_name));
        if !valid || !value["models"].is_array() {
            return Ok(crate::bad("Invalid combo name or models"));
        }
        let key = value["id"].as_str();
        let name = value["name"].as_str();
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM combos WHERE name=? AND id<>?)",
            params![name, key],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(crate::bad("Combo name already exists"));
        }
        tx.execute("INSERT INTO combos(id,name,data,sort_order,created_at,updated_at) VALUES(?,?,?,?,?,?)
            ON CONFLICT(id) DO UPDATE SET name=excluded.name, data=excluded.data,updated_at=excluded.updated_at",params![key,name,value.to_string(),value["sortOrder"].as_i64().unwrap_or_default(),value["createdAt"].as_str(),now])?;
        crate::admin::normalize_response(&tx, &mut value)?;
        value
    };
    tx.commit()?;
    Ok((status, Json(response)).into_response())
}
