use super::*;
use anyhow::Context;
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeSet;

pub(super) fn catalog(db: &Connection) -> Result<BTreeMap<String, Vec<Value>>> {
    let mut result = BTreeMap::<String, Vec<Value>>::new();
    for (key, items) in dashboard::values(db, "syncedAvailableModels")? {
        let provider = key.split(':').next().unwrap();
        let models = result.entry(provider.to_owned()).or_default();
        for item in items.as_array().into_iter().flatten() {
            if !models.iter().any(|m| m["id"] == item["id"]) {
                models.push(item.clone());
            }
        }
    }
    Ok(result)
}

pub(super) fn aliases(
    db: &Connection,
    provider: &str,
    remove: &[&str],
    add: &[&str],
) -> Result<Value> {
    let compatible =
        provider.starts_with("openai-compatible-") || provider.starts_with("anthropic-compatible-");
    if !compatible && provider != "openrouter" {
        return Ok(json!({"assigned":[],"removed":[]}));
    }
    let prefix = if compatible {
        provider
    } else {
        billing::PUBLIC["aliases"][provider]
            .as_str()
            .unwrap_or(provider)
    };
    let display = db
        .query_row(
            "SELECT prefix FROM provider_nodes WHERE id=?",
            [provider],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_else(|| prefix.into());
    let mut aliases = dashboard::values(db, "modelAliases")?;
    let mut managed: BTreeSet<String> = serde_json::from_value(
        dashboard::values(db, "managedModelAliasNames")?
            .remove("names")
            .unwrap_or(json!([])),
    )?;
    let mut removed = vec![];
    let mut assigned = vec![];
    let targets: BTreeSet<_> = remove.iter().map(|m| format!("{prefix}/{m}")).collect();
    for name in managed.clone() {
        if aliases
            .get(&name)
            .and_then(Value::as_str)
            .is_some_and(|id| targets.contains(id))
        {
            db.execute(
                "DELETE FROM key_value WHERE namespace='modelAliases' AND key=?",
                [&name],
            )?;
            aliases.remove(&name);
            managed.remove(&name);
            removed.push(name);
        }
    }
    for id in add {
        let target = format!("{prefix}/{id}");
        if let Some((existing, _)) = aliases.iter().find(|(_, value)| **value == target) {
            assigned.push(existing.clone());
            continue;
        }
        let Some(base) = id.rsplit('/').find(|s| !s.trim().is_empty()) else {
            continue;
        };
        let mut candidates = [base.to_string(), format!("{display}-{base}")]
            .into_iter()
            .chain(
                (2..=5000).flat_map(|n| [format!("{display}-{base}-{n}"), format!("{base}-{n}")]),
            );
        if let Some(name) = candidates.find(|candidate| !aliases.contains_key(candidate)) {
            native::put(db, "modelAliases", &name, &json!(target))?;
            aliases.insert(name.clone(), json!(target));
            managed.insert(name.clone());
            assigned.push(name);
        }
    }
    native::put(db, "managedModelAliasNames", "names", &json!(managed))?;
    Ok(json!({"removed":removed,"assigned":assigned}))
}

pub(super) fn sync(
    db: &Connection,
    provider: &str,
    connection: &str,
    items: &[Value],
    free_only: bool,
) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let key = format!("{provider}:{connection}");
    let previous = dashboard::values(&tx, "syncedAvailableModels")?
        .remove(&key)
        .unwrap_or(json!([]));
    let old = previous.as_array().context("Invalid model inventory")?;
    let mut models = vec![];
    let mut ids = BTreeSet::new();
    for item in items {
        let Some(id) = item["id"]
            .as_str()
            .or_else(|| item["name"].as_str())
            .or_else(|| item.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if (free_only && !inbox::free(provider, id, item)) || !ids.insert(id) {
            continue;
        }
        let mut model = json!({"id":id,"name":item["name"].as_str().unwrap_or(id),"source":"imported","apiFormat":item["apiFormat"].as_str().unwrap_or("chat-completions")});
        for k in [
            "supportedEndpoints",
            "supportedInApi",
            "contextWindow",
            "maxInputTokens",
            "maxOutputTokens",
            "supportedThinkingEfforts",
        ] {
            if let Some(value) = item.get(k) {
                model[k] = value.clone();
            }
        }
        models.push(model);
    }
    let added: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| !old.iter().any(|m| m["id"] == **id))
        .collect();
    let removed: Vec<_> = old
        .iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| !ids.contains(id))
        .collect();
    let updated = models
        .iter()
        .filter(|m| old.iter().any(|o| o["id"] == m["id"] && o != *m))
        .count();
    native::put(&tx, "syncedAvailableModels", &key, &json!(models))?;
    tx.execute("UPDATE provider_connections SET synced_models_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",[connection])?;
    let mut custom = dashboard::values(&tx, "customModels")?
        .remove(provider)
        .unwrap_or(json!([]));
    let custom_rows = custom.as_array_mut().context("Invalid custom models")?;
    let before = custom_rows.len();
    custom_rows.retain(|m| m["source"] != "sync" || m["isHidden"] == true);
    let pruned = before - custom_rows.len();
    if pruned > 0 {
        native::put(&tx, "customModels", provider, &custom)?;
    }
    let overrides = dashboard::values(&tx, "modelCompatOverrides")?
        .remove(provider)
        .unwrap_or(json!([]));
    let active = catalog(&tx)?.remove(provider).unwrap_or_default();
    let dropped: Vec<_> = removed
        .iter()
        .copied()
        .filter(|id| !active.iter().any(|m| m["id"] == **id))
        .collect();
    let visible: Vec<_> = active
        .iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| {
            ![&overrides, &custom]
                .iter()
                .flat_map(|v| v.as_array().into_iter().flatten())
                .any(|m| m["id"] == **id && m["isHidden"] == true)
        })
        .collect();
    let changes = aliases(&tx, provider, &dropped, &visible)?;
    inbox::observe(&tx, provider, items)?;
    let stale: Vec<_> = dashboard::combo_rows(&tx)?
        .into_iter()
        .filter(|combo| {
            combo["models"].as_array().into_iter().flatten().any(|m| {
                m["model"]
                    .as_str()
                    .or_else(|| m.as_str())
                    .is_some_and(|s| dropped.iter().any(|id| s == format!("{provider}/{id}")))
            })
        })
        .map(|combo| combo["name"].clone())
        .collect();
    let imported: Vec<_> = models.iter().filter(|m| !old.contains(m)).collect();
    let total = added.len() + removed.len() + updated;
    let logged = total + pruned > 0;
    if logged {
        tx.execute("INSERT INTO call_logs(id,timestamp,method,path,status,model,provider,connection_id,request_type,response_body)
            VALUES(?,strftime('%Y-%m-%dT%H:%M:%fZ','now'),'GET',?,200,'model-sync',?,?,'model-sync',?)",
            params![uuid::Uuid::new_v4().to_string(),format!("/api/providers/{connection}/models"),provider,connection,json!({"added":added,"removed":removed,"updated":updated,"syncedModels":models.len()}).to_string()])?;
    }
    tx.commit()?;
    Ok(
        json!({"ok":true,"provider":provider,"mode":"sync","source":"api","syncedModels":models.len(),"addedModelIds":added,"removedModelIds":removed,"importFreeOnly":free_only,"freeFilterEmpty":free_only&&models.is_empty(),"availableModelsCount":active.len(),"syncedAliases":changes["assigned"].as_array().unwrap().len(),
        "modelChanges":{"added":added.len(),"removed":removed.len(),"updated":updated,"total":total},
        "customModelChanges":{"added":0,"removed":pruned,"updated":0,"total":pruned},
        "importedCount":added.len(),"updatedCount":updated,"importedChanges":{"added":added.len(),"updated":updated,"unchanged":models.len()-imported.len(),"total":imported.len()},
        "logged":logged,"models":custom,"importedModels":imported,"staleComboRefs":stale,"prunedComboRefs":[]}),
    )
}

#[test]
fn manual_aliases_survive_sync_and_collisions() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE provider_nodes(id,prefix);CREATE TABLE key_value(namespace,key,value,PRIMARY KEY(namespace,key));
        INSERT INTO provider_nodes VALUES('openai-compatible-test','bench');")?;
    let id = "openai-compatible-test";
    native::put(
        &db,
        "modelAliases",
        "own",
        &json!(format!("{id}/vendor/model")),
    )?;
    native::put(&db, "modelAliases", "model", &json!("other/model"))?;
    let first = aliases(&db, id, &[], &["vendor/model", "second/model"])?;
    assert_eq!(first["assigned"], json!(["own", "bench-model"]));
    let removed = aliases(&db, id, &["vendor/model", "second/model"], &[])?;
    assert_eq!(removed["removed"], json!(["bench-model"]));
    let after = dashboard::values(&db, "modelAliases")?;
    assert_eq!(after["own"], format!("{id}/vendor/model"));
    assert_eq!(after["model"], "other/model");
    Ok(())
}
