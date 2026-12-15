use super::*;
use rusqlite::Connection;
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

static REGISTRY: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/model-lists.json")).expect("media registry")
});
static METADATA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/media-metadata.json")).expect("media metadata")
});

fn contains(list: &Value, name: &str) -> bool {
    list.as_array().is_some_and(|a| a.iter().any(|v| v == name))
}

pub(super) fn list(
    db: &Connection,
    kind: &str,
    endpoint: &str,
    policy: Option<&keys::Policy>,
) -> Result<Vec<Value>> {
    if policy.is_some_and(|p| !p.restrictions.visible(false) || p.quotas.models.is_some()) {
        return Ok(vec![]);
    }
    let tx = db.unchecked_transaction()?;
    let settings = dashboard::values(&tx, "settings")?;
    let blocked = settings.get("blockedProviders").unwrap_or(&Value::Null);
    let custom = dashboard::values(&tx, "customModels")?;
    let overrides = dashboard::values(&tx, "modelCompatOverrides")?;
    let mut active = HashMap::<String, Vec<Value>>::new();
    let mut stmt = tx.prepare(
        "SELECT id,provider,provider_specific_data FROM provider_connections WHERE is_active=1",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let connection: String = row.get(0)?;
        if policy.is_some_and(|p| !p.connections.is_empty() && !p.connections.contains(&connection))
        {
            continue;
        }
        let data = row
            .get::<_, Option<String>>(2)?
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_default();
        active.entry(row.get(1)?).or_default().push(data);
    }
    let now = routing::timestamp();
    let mut data = Vec::new();
    let mut seen = HashSet::new();
    let mut names = HashMap::<String, HashSet<String>>::new();
    let mut add = |id: &str, provider: &str, m: &Value| {
        let (prefix, raw) = id.split_once('/').unwrap_or((provider, id));
        let alias = billing::PUBLIC["aliases"][provider]
            .as_str()
            .unwrap_or(provider);
        let keyless = contains(&billing::PUBLIC["noAuth"], provider)
            && policy.is_none_or(|p| p.connections.is_empty());
        if [provider, alias, prefix]
            .iter()
            .any(|key| contains(blocked, key))
            || !keyless
                && ![provider, alias]
                    .into_iter()
                    .filter_map(|key| active.get(key))
                    .flatten()
                    .any(|config| {
                        !contains(&config["excludedModels"], raw)
                            && !contains(&config["excludedModels"], id)
                    })
            || policy.is_some_and(|p| {
                !p.allows(id)
                    || p.provider.as_ref().is_some_and(|v| v != provider)
                    || p.groups
                        .as_ref()
                        .is_some_and(|g| !g.target(provider, prefix, raw))
            })
            || [provider, alias]
                .into_iter()
                .flat_map(|key| [custom.get(key), overrides.get(key)])
                .flatten()
                .filter_map(Value::as_array)
                .flatten()
                .any(|v| {
                    (v["id"] == raw || v["id"] == id)
                        && (v["isHidden"] == true || contains(&v["hiddenModalities"], endpoint))
                })
            || !seen.insert(id.to_owned())
        {
            return;
        }
        let mut item =
            json!({"id":id,"object":"model","created":now,"owned_by":provider,"type":kind});
        if let Some(meta) = METADATA[kind][id].as_object() {
            item.as_object_mut().unwrap().extend(meta.clone());
        } else {
            item["name"] = json!(m["name"].as_str().unwrap_or(raw));
        }
        if let Some(name) = item["name"].as_str() {
            names
                .entry(name.to_owned())
                .or_default()
                .insert(prefix.to_owned());
        }
        if kind == "embedding" {
            item["root"] = json!(raw);
            if let Some(n) = m.get("dimensions") {
                item["dimensions"] = n.clone();
            }
        }
        if matches!(kind, "image" | "video") {
            item["input_modalities"] = m
                .get("inputModalities")
                .cloned()
                .unwrap_or_else(|| json!(["text"]));
            item["output_modalities"] = json!([kind]);
            for (src, dst) in [
                ("supportedSizes", "supported_sizes"),
                ("mediaCapabilities", "media_capabilities"),
                ("description", "description"),
            ] {
                if let Some(value) = m.get(src) {
                    item[dst] = value.clone();
                }
            }
        }
        data.push(item);
    };
    for m in REGISTRY[kind].as_array().unwrap() {
        add(
            m["id"].as_str().unwrap(),
            m["provider"].as_str().unwrap(),
            m,
        );
    }
    for (provider, models) in &custom {
        for m in models.as_array().into_iter().flatten() {
            if let Some(id) = m["id"].as_str()
                && contains(&m["supportedEndpoints"], endpoint)
            {
                add(&format!("{provider}/{id}"), provider, m);
            }
        }
    }
    // The unified catalog lists providers without credentials before connected ones.
    data.sort_by_key(|item| {
        !contains(
            &billing::PUBLIC["noAuth"],
            item["owned_by"].as_str().unwrap_or_default(),
        )
    });
    for item in &mut data {
        if let Some(name) = item["name"].as_str()
            && names.get(name).is_some_and(|prefixes| prefixes.len() > 1)
            && let Some((prefix, _)) = item["id"].as_str().and_then(|s| s.split_once('/'))
        {
            item["name"] = json!(format!("{prefix}/{name}"));
        }
    }
    Ok(data)
}
