use super::*;
use std::{collections::HashMap, sync::LazyLock};

static BASE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/radar-catalog.json")).expect("built-in catalog")
});

fn identity(row: &Value) -> (&str, &str) {
    (
        row["provider"].as_str().unwrap_or_default(),
        row["modelId"].as_str().unwrap_or_default(),
    )
}

fn valid_model(row: &Value, v1: bool) -> bool {
    let https = |s: &Value, port: bool| {
        s.as_str()
            .and_then(|s| reqwest::Url::parse(s).ok())
            .is_some_and(|u| {
                u.scheme() == "https"
                    && u.username().is_empty()
                    && u.password().is_none()
                    && (port || u.port().is_none())
            })
    };
    if !row["setup"]["keyUrl"].is_null() && !https(&row["setup"]["keyUrl"], false) {
        return false;
    }
    if v1 {
        return true;
    }
    let known = !row["contextWindow"].is_null()
        || ["vision", "tools", "thinking"]
            .iter()
            .any(|&k| !row["capabilities"][k].is_null());
    row["metadataEvidenceUrls"]
        .as_array()
        .is_some_and(|urls| (!known || !urls.is_empty()) && urls.iter().all(|u| https(u, true)))
}

fn overlay(entry: &mut Value, model: &Value, v1: bool) {
    for key in [
        "provider",
        "modelId",
        "displayName",
        "familyId",
        "contextWindow",
        "freeType",
        "capabilities",
        "limits",
        "setup",
    ] {
        entry[key] = model[key].clone();
    }
    for key in [
        "gatedTokensPerMonth",
        "trainsOnPrompts",
        "eligibilityGate",
        "gates",
    ] {
        if matches!(key, "gates" | "eligibilityGate") && model.get(key).is_none() {
            continue;
        }
        if !model[key].is_null() {
            entry[key] = model[key].clone();
        } else if let Some(map) = entry.as_object_mut() {
            map.remove(key);
        }
    }
    entry["metadataEvidenceUrls"] = if v1 {
        json!([])
    } else {
        model["metadataEvidenceUrls"].clone()
    };
    if v1 {
        for key in ["tools", "vision", "thinking"] {
            if entry["capabilities"][key] == false {
                entry["capabilities"][key] = Value::Null;
            }
        }
    }
    entry["tos"] = if model["tosRisk"] == "other" {
        json!("unknown")
    } else {
        model["tosRisk"].clone()
    };
    entry["origin"] = json!("radar");
    let budget = &model["budget"];
    let (tokens, pool) = match budget["kind"].as_str() {
        Some("per_model") => (budget["tokensPerMonth"].clone(), Value::Null),
        Some("shared_pool") => (budget["tokensPerMonth"].clone(), budget["poolId"].clone()),
        _ => {
            let gated = model["gates"]
                .as_array()
                .is_some_and(|gs| gs.iter().any(|g| g != "new-accounts-only"))
                && model["gatedTokensPerMonth"].as_u64().unwrap_or_default() > 0;
            if gated {
                (
                    model["gatedTokensPerMonth"].clone(),
                    model
                        .get("gatedPoolId")
                        .unwrap_or(&entry["poolKey"])
                        .clone(),
                )
            } else {
                (json!(0), entry["poolKey"].clone())
            }
        }
    };
    entry["monthlyTokens"] = tokens;
    entry["poolKey"] = pool;
}

fn merged(feed: &Value, local: &Value, older: bool) -> Vec<Value> {
    let states: HashMap<_, _> = local["states"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (identity(row), row))
        .collect();
    let mut keys = Vec::new();
    let mut origins = HashMap::new();
    for item in BASE["entries"].as_array().unwrap() {
        let key = identity(item);
        if origins.insert(key, item).is_none() {
            keys.push(key);
        }
    }
    let mut models = HashMap::new();
    if !older {
        for item in feed["models"].as_array().unwrap() {
            let key = identity(item);
            if models.insert(key, item).is_none() && !origins.contains_key(&key) {
                keys.push(key);
            }
        }
    }
    keys.into_iter()
        .filter_map(|key| {
            let state = states.get(&key);
            if state.is_some_and(|s| s["tombstoned"] == true) {
                return None;
            }
            let mut item = origins
                .get(&key)
                .map(|b| (*b).clone())
                .unwrap_or_else(|| json!({"enabled":true,"creditTokens":0}));
            let model = models.get(&key);
            if let Some(m) = model {
                overlay(&mut item, m, feed["schemaVersion"] == 1);
            }
            if let Some(s) = state {
                for k in ["displayName", "enabled"] {
                    if !s[k].is_null() {
                        item[k] = s[k].clone();
                        item["origin"] = json!("local");
                    }
                }
            }
            if model.is_some_and(|m| m["enabled"] == false) {
                item["enabled"] = json!(false);
                item["disabledBy"] = json!("radar");
            }
            Some(item)
        })
        .collect()
}

pub(super) async fn catalog(State(app): State<App>) -> Response {
    app.store
        .run(|db| {
            if feeds::opted_in(db)?
                && let Some((mut meta, payload)) = feeds::read(db, "catalog")?
                && let Ok(feed) = serde_json::from_str::<Value>(&payload)
                && feeds::SCHEMAS["catalog"].is_valid(&feed)
                && feed["models"].as_array().is_some_and(|models| {
                    models
                        .iter()
                        .all(|m| valid_model(m, feed["schemaVersion"] == 1))
                })
            {
                let older = meta["generatedAt"].as_str().and_then(|s| s.get(..10))
                    < BASE["curatedAt"].as_str();
                let entries = merged(&feed, &states(db)?, older);
                meta["olderThanRelease"] = json!(older);
                meta["rowSum"] = feed["totals"]["rowSum"].clone();
                meta["priceReference"] = feed["priceReference"].clone();
                return Ok(ok(json!({"entries":entries,"meta":meta})));
            }
            Ok(ok(json!({"entries":BASE["entries"],"meta":null})))
        })
        .await
        .unwrap_or_else(internal)
}
