use super::*;
use axum::http::{HeaderMap, HeaderName};
use rusqlite::Connection;

fn merge(item: &mut Value, changes: &Value, override_only: bool) {
    for field in [
        "normalizeToolCallId",
        "preserveOpenAIDeveloperRole",
        "upstreamHeaders",
    ] {
        if let Some(v) = changes.get(field) {
            if v.is_null()
                || v.as_object().is_some_and(|h| h.is_empty())
                || (override_only && field == "normalizeToolCallId" && v == false)
            {
                item.as_object_mut().unwrap().remove(field);
            } else {
                item[field] = v.clone()
            }
        }
    }
    if let Some(protocols) = changes["compatByProtocol"].as_object() {
        for (protocol, patch) in protocols {
            let mut flags = item["compatByProtocol"][protocol].clone();
            if !flags.is_object() {
                flags = json!({})
            }
            merge(&mut flags, patch, false);
            if flags.as_object().unwrap().is_empty() {
                if let Some(o) = item["compatByProtocol"].as_object_mut() {
                    o.remove(protocol);
                }
            } else {
                item["compatByProtocol"][protocol] = flags
            }
        }
        if item["compatByProtocol"]
            .as_object()
            .is_some_and(|v| v.is_empty())
        {
            item.as_object_mut().unwrap().remove("compatByProtocol");
        }
    }
}

fn header_fields(values: &Value, headers: &mut HeaderMap) -> Result<()> {
    let Some(entries) = values.as_object() else {
        return Ok(());
    };
    ensure!(entries.len() <= 16, "Too many extra headers");
    for (key, v) in entries {
        let name = HeaderName::from_bytes(key.trim().as_bytes())?;
        ensure!(
            !matches!(
                name.as_str(),
                "host"
                    | "connection"
                    | "content-length"
                    | "keep-alive"
                    | "proxy-connection"
                    | "transfer-encoding"
                    | "te"
                    | "trailer"
                    | "upgrade"
                    | "authorization"
                    | "proxy-authorization"
                    | "cookie"
                    | "x-api-key"
                    | "x-goog-api-key"
            ),
            "Reserved upstream header"
        );
        let value = HeaderValue::from_str(
            v.as_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid header value"))?,
        )?;
        headers.insert(name, value);
    }
    Ok(())
}
pub fn extra_headers(config: &Value, protocol: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    header_fields(&config["upstreamHeaders"], &mut headers)?;
    header_fields(
        &config["compatByProtocol"][protocol]["upstreamHeaders"],
        &mut headers,
    )?;
    Ok(headers)
}
fn check_headers(config: &Value) -> Result<()> {
    let mut headers = HeaderMap::new();
    header_fields(&config["upstreamHeaders"], &mut headers)?;
    if let Some(protocols) = config["compatByProtocol"].as_object() {
        for flags in protocols.values() {
            header_fields(&flags["upstreamHeaders"], &mut headers)?;
        }
    }
    Ok(())
}

pub(super) fn change(
    db: &Connection,
    method: Method,
    q: BTreeMap<String, String>,
    body: Value,
    sync: bool,
) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    let mut all = dashboard::values(&tx, "customModels")?;
    let mut overrides = dashboard::values(&tx, "modelCompatOverrides")?;
    if sync {
        let mut catalogs = inventory::catalog(&tx)?;
        if let Some(provider) = q.get("provider") {
            let models = catalogs.remove(provider).unwrap_or_default();
            return Ok(Json(json!({"models":models,"authoritative":matches!(provider.as_str(),"cursor"|"codex"|"antigravity")&&!models.is_empty()})).into_response());
        }
        return Ok(Json(catalogs).into_response());
    }
    if method == Method::GET {
        let mut hidden = BTreeMap::<String, std::collections::BTreeSet<String>>::new();
        for (provider, list) in all.iter().chain(&overrides) {
            for m in list.as_array().into_iter().flatten() {
                if (m["isHidden"] == true
                    || m["hiddenModalities"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|s| s == "chat")))
                    && let Some(id) = m["id"].as_str()
                {
                    hidden
                        .entry(provider.clone())
                        .or_default()
                        .insert(id.to_owned());
                }
            }
        }
        let adapters = q.get("provider").map_or_else(
            || json!({}),
            |provider| {
                let statuses = &billing::PUBLIC["adapters"];
                statuses
                    .get(provider)
                    .unwrap_or(&statuses["unknown"])
                    .clone()
            },
        );
        let mut contexts = vec![];
        let mut outputs = vec![];
        let (models, compat) = if let Some(id) = q.get("provider") {
            contexts = native::rows(
                &tx,
                "SELECT model_id,real_context context_window_override,source context_window_override_source FROM model_context_overrides WHERE provider=?",
                [id],
            )?;
            outputs = native::rows(
                &tx,
                "SELECT model_id,cast(override_value AS INTEGER) max_output_token_override FROM model_capability_overrides WHERE provider=? AND override_key='max_output_tokens'",
                [id],
            )?;
            let mut models = all.remove(id).unwrap_or(json!([]));
            for model in models.as_array_mut().into_iter().flatten() {
                let model_id = model["id"].clone();
                for row in contexts
                    .iter()
                    .chain(&outputs)
                    .filter(|r| r["modelId"] == model_id)
                {
                    for (key, value) in row.as_object().unwrap() {
                        if key != "modelId" {
                            model[key] = value.clone();
                        }
                    }
                }
            }
            (models, overrides.remove(id).unwrap_or(json!([])))
        } else {
            (json!(all), json!([]))
        };
        return Ok(Json(json!({"models":models,"modelCompatOverrides":compat,"hiddenModelsByProvider":hidden,"modelContextOverrides":contexts,"modelOutputOverrides":outputs,"endpointAdapters":adapters})).into_response());
    }
    let data = if matches!(method, Method::POST | Method::PUT) {
        match validation::normalize("provider-models", body) {
            Ok(v) => v,
            Err(e) => return Ok(bad(e)),
        }
    } else {
        body
    };
    let provider = if matches!(method, Method::POST | Method::PUT) {
        data["provider"].as_str()
    } else {
        q.get("provider").map(String::as_str)
    };
    let Some(id) = provider.filter(|v| config::valid_name(v)) else {
        return Ok(bad("Missing provider"));
    };
    let mut models: Vec<Value> = serde_json::from_value(all.remove(id).unwrap_or(json!([])))?;
    let mut compat: Vec<Value> = serde_json::from_value(overrides.remove(id).unwrap_or(json!([])))?;
    let mut save_models = true;
    let mut save_compat = false;
    let result = match method {
        Method::PATCH => {
            let mut ids = vec![];
            let mut seen = std::collections::HashSet::new();
            let single = q
                .get("modelId")
                .or_else(|| q.get("model"))
                .map(String::as_str);
            for key in data["modelIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .chain(single)
                .map(str::trim)
            {
                if !key.is_empty() && seen.insert(key) {
                    ids.push(key)
                }
            }
            if ids.is_empty() || !data["isHidden"].is_boolean() {
                return Ok(bad("Expected models and isHidden"));
            }
            save_models = false;
            for key in &ids {
                if let Some(m) = models.iter_mut().find(|m| m["id"] == *key) {
                    m["isHidden"] = data["isHidden"].clone();
                    save_models = true;
                } else {
                    let mut item = compat
                        .iter()
                        .find(|m| m["id"] == *key)
                        .cloned()
                        .unwrap_or(json!({"id":key}));
                    item["isHidden"] = data["isHidden"].clone();
                    compat.retain(|m| m["id"] != *key);
                    compat.push(item);
                    save_compat = true;
                }
            }
            let aliases = if data["isHidden"] == true {
                inventory::aliases(&tx, id, &ids, &[])?
            } else {
                inventory::aliases(&tx, id, &[], &ids)?
            };
            json!({"ok":true,"updated":ids.len(),"models":models,"modelCompatOverrides":compat,"aliasChanges":aliases})
        }
        Method::DELETE => {
            if q.get("all").is_some_and(|v| v == "true") {
                let changes = inventory::aliases(
                    &tx,
                    id,
                    &models
                        .iter()
                        .filter_map(|m| m["id"].as_str())
                        .collect::<Vec<_>>(),
                    &[],
                )?;
                models.clear();
                json!({"cleared":true,"aliasChanges":changes})
            } else if let Some(model) = q.get("model").filter(|s| !s.is_empty()) {
                let prior = models.len();
                models.retain(|m| m["id"] != *model);
                let mut removed = prior != models.len();
                if !removed {
                    for (key, mut list) in dashboard::values(&tx, "syncedAvailableModels")? {
                        if key.split(':').next() != Some(id) {
                            continue;
                        }
                        if let Some(arr) = list.as_array_mut() {
                            let count = arr.len();
                            arr.retain(|m| m["id"] != *model);
                            if count != arr.len() {
                                native::put(&tx, "syncedAvailableModels", &key, &list)?;
                                removed = true;
                            }
                        }
                    }
                }
                json!({"removed":removed,"aliasChanges":inventory::aliases(&tx,id,&[model],&[])?})
            } else {
                return Ok(bad("Missing model"));
            }
        }
        Method::POST | Method::PUT => {
            if let Err(e) = check_headers(&data) {
                return Ok(bad(e));
            }
            let key = data["modelId"].as_str().unwrap();
            let name = data["modelName"].as_str().filter(|v| !v.is_empty());
            if let Some(item) = models.iter_mut().find(|m| m["id"] == key) {
                if method == Method::PUT {
                    if let Some(name) = name {
                        item["name"] = json!(name)
                    }
                    for field in ["apiFormat", "supportedEndpoints"] {
                        if let Some(v) = data.get(field) {
                            item[field] = v.clone()
                        }
                    }
                    merge(item, &data, false);
                }
                json!({"model":item})
            } else if method == Method::POST {
                let mut item = json!({"id":key,"name":name.unwrap_or(key),"source":data["source"].as_str().filter(|v|!v.is_empty()).unwrap_or("manual"),"apiFormat":data["apiFormat"].as_str().unwrap_or("chat-completions"),"supportedEndpoints":data.get("supportedEndpoints").cloned().unwrap_or(json!(["chat"]))});
                if data.get("supportedEndpoints").is_some() {
                    item["endpointCapabilitySource"] = json!("operator");
                }
                models.push(item.clone());
                json!({"model":item})
            } else {
                let fields = data.as_object().unwrap();
                if fields.len() <= 2
                    || !fields.keys().all(|k| {
                        matches!(
                            k.as_str(),
                            "provider"
                                | "modelId"
                                | "normalizeToolCallId"
                                | "preserveOpenAIDeveloperRole"
                                | "upstreamHeaders"
                                | "compatByProtocol"
                        )
                    })
                {
                    return Ok(admin::missing());
                }
                if !config::known_provider(id)
                    && !tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM provider_nodes WHERE id=?)",
                        [id],
                        |r| r.get::<_, bool>(0),
                    )?
                {
                    return Ok(bad("Unknown provider"));
                }
                let mut item = compat
                    .iter()
                    .find(|m| m["id"] == key)
                    .cloned()
                    .unwrap_or(json!({"id":key}));
                merge(&mut item, &data, true);
                compat.retain(|m| m["id"] != key);
                if item.as_object().unwrap().len() > 1 {
                    compat.push(item)
                }
                save_models = false;
                save_compat = true;
                json!({"ok":true,"modelCompatOverrides":compat})
            }
        }
        _ => return Ok(admin::missing()),
    };
    if save_models {
        native::put(&tx, "customModels", id, &json!(models))?
    }
    if save_compat {
        native::put(&tx, "modelCompatOverrides", id, &json!(compat))?
    }
    tx.commit()?;
    Ok(Json(result).into_response())
}
#[test]
fn protocol_overrides() -> Result<()> {
    let v = json!({"upstreamHeaders":{"X-Local":"default"},"compatByProtocol":{"claude":{"upstreamHeaders":{"x-local":"claude"}}}});
    assert_eq!(extra_headers(&v, "claude")?["x-local"], "claude");
    assert_eq!(extra_headers(&v, "openai")?["x-local"], "default");
    assert!(check_headers(&json!({"upstreamHeaders":{"Content-Length":"7"}})).is_err());
    assert!(
        check_headers(&json!({"compatByProtocol":{"claude":{"upstreamHeaders":{"X-Foo":"a\nb"}}}}))
            .is_err()
    );
    Ok(())
}
