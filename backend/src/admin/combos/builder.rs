use super::*;
use std::collections::HashMap;

pub(super) static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../schema/combo-catalog.json")).unwrap()
});
fn text(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}
fn number(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| text(v)?.parse().ok())
}
fn connection(c: &Value) -> Vec<Value> {
    let Some(id) = text(&c["id"]) else {
        return vec![];
    };
    let active = c["isActive"] != false;
    let until = number(&c["rateLimitedUntil"]);
    let status = if !active {
        "inactive"
    } else if until.is_some_and(|t| t > Utc::now().timestamp_millis()) {
        "rate-limited"
    } else if text(&c["testStatus"]).is_some_and(|status| {
        let s = status.to_lowercase();
        s.contains("fail") || s.contains("error")
    }) {
        "error"
    } else {
        "active"
    };
    let label = ["name", "displayName", "email"]
        .iter()
        .find_map(|k| text(&c[*k]))
        .map(String::from)
        .unwrap_or_else(|| format!("Account #{}", id.chars().take(6).collect::<String>()));
    let item = json!({"id":id,"label":label,"type":text(&c["authType"]).unwrap_or("unknown"),"status":status,"priority":number(&c["priority"]).unwrap_or(0),"isActive":active,"defaultModel":text(&c["defaultModel"]),"rateLimitedUntil":until,"lastError":text(&c["lastError"]),"lastTested":text(&c["lastTested"])});
    let fps = items(&c["providerSpecificData"]["fingerprints"])
        .iter()
        .filter_map(text)
        .collect::<Vec<_>>();
    if fps.is_empty() {
        return vec![item];
    }
    fps.iter()
        .enumerate()
        .map(|(i, fp)| {
            let mut value = item.clone();
            value["id"] = json!(format!("{id}|fp|{fp}"));
            value["label"] = json!(format!("Account {}", i + 1));
            value
        })
        .collect()
}
fn rank(source: &Value) -> u8 {
    match source.as_str() {
        Some("imported") => 0,
        Some("system") => 1,
        Some("custom") => 2,
        _ => 3,
    }
}
fn lower(s: &Value) -> String {
    s.as_str().unwrap_or_default().to_lowercase()
}
fn dynamic(id: &str, node: &Value) -> Value {
    let kind = text(&node["type"]).unwrap_or(id);
    let prefix = text(&node["prefix"]);
    let (icon, color) = match kind {
        "openai-compatible" => ("api", "#10A37F"),
        "anthropic-compatible" => ("api", "#D97757"),
        "anthropic-compatible-cc" => ("smart_toy", "#D97757"),
        _ => ("api", "#6B7280"),
    };
    let openai = id.starts_with("openai-compatible-");
    let anthropic = id.starts_with("anthropic-compatible-");
    let cc = id.starts_with("anthropic-compatible-cc-");
    let fallback = if openai {
        "Compatible (openai)"
    } else if cc {
        "CC Compatible"
    } else if anthropic {
        "Compatible (anthropic)"
    } else {
        id
    };
    json!({"providerId":id,"providerType":kind,"displayName":text(&node["name"]).or(prefix).unwrap_or(fallback),"alias":prefix.unwrap_or(id),"prefix":prefix,"icon":icon,"color":color,"source":"provider-node","acceptsArbitraryModel":openai||anthropic,"models":[]})
}
fn merge(models: &mut Vec<Value>, raw: &Value, custom: bool, prefix: &str) {
    let Some(id) = text(&raw["id"]).or_else(|| text(raw)) else {
        return;
    };
    let imported = !custom
        || matches!(
            text(&raw["source"]),
            Some("api-sync" | "auto-sync" | "imported")
        );
    let source = json!(if imported { "imported" } else { "custom" });
    let existing = models.iter().position(|m| m["id"] == id);
    let mut v = existing.map(|index| models[index].clone()).unwrap_or_else(
        || json!({"id":id,"name":id,"qualifiedModel":format!("{prefix}/{id}"),"sources":[]}),
    );
    let sources = v["sources"].as_array_mut().unwrap();
    if !sources.contains(&source) {
        sources.push(source.clone());
        sources.sort_by_key(rank)
    }
    if custom || rank(&source) <= rank(&v["source"]) {
        v["source"] = source;
        if let Some(name) = text(&raw["name"]) {
            v["name"] = json!(name)
        }
        if !items(&raw["supportedEndpoints"]).is_empty() {
            v["supportedEndpoints"] = raw["supportedEndpoints"].clone()
        }
        if custom && let Some(format) = text(&raw["apiFormat"]) {
            v["apiFormat"] = json!(format)
        }
        let caps = &CATALOG["capabilities"][id];
        for (i, field) in ["contextLength", "outputTokenLimit", "supportsThinking"]
            .iter()
            .enumerate()
        {
            let supplied = if i == 0 {
                raw.get("contextWindow")
                    .or_else(|| raw.get("inputTokenLimit"))
            } else {
                raw.get(*field)
            };
            if let Some(x) = supplied
                .or_else(|| if custom { None } else { caps.get(i) })
                .filter(|x| !x.is_null())
            {
                v[*field] = x.clone()
            }
        }
    }
    if let Some(i) = existing {
        models[i] = v
    } else {
        models.push(v)
    }
}
pub(super) struct Models {
    pub(super) custom: BTreeMap<String, Value>,
    pub(super) synced: BTreeMap<String, Value>,
    overrides: BTreeMap<String, Value>,
}
impl Models {
    pub(super) fn load(db: &Connection) -> Result<Self> {
        Self::with_inventory(db, dashboard::values(db, "syncedAvailableModels")?)
    }
    pub(super) fn with_inventory(db: &Connection, synced: BTreeMap<String, Value>) -> Result<Self> {
        Ok(Self {
            custom: dashboard::values(db, "customModels")?,
            synced,
            overrides: dashboard::values(db, "modelCompatOverrides")?,
        })
    }
    pub(super) fn hidden(&self, p: &str, id: &str, endpoint: &str) -> bool {
        let find = |map: &BTreeMap<String, Value>| {
            map.get(p)
                .and_then(|v| items(v).iter().find(|m| m["id"] == id))
                .cloned()
        };
        if let Some(row) = find(&self.custom)
            && let Some(b) = row["isHidden"].as_bool()
        {
            return b;
        }
        find(&self.overrides).is_some_and(|v| {
            items(&v["hiddenModalities"]).iter().any(|s| s == endpoint)
                || (endpoint == "chat" && v["isHidden"] == true)
        })
    }
    fn fill(&self, p: &str, provider: &mut Value) {
        let prefix = if provider["source"] == "provider-node" {
            text(&provider["alias"]).unwrap_or(p)
        } else {
            p
        }
        .to_owned();
        let mut models = items(&provider["models"]).to_vec();
        let mut changed = false;
        for (key, rows) in &self.synced {
            if key.split_once(':').is_none_or(|(id, _)| id != p) {
                continue;
            }
            for row in items(rows) {
                merge(&mut models, row, false, &prefix);
                changed = true
            }
        }
        if let Some(rows) = self.custom.get(p) {
            for row in items(rows) {
                merge(&mut models, row, true, &prefix);
                changed = true
            }
        }
        models.retain(|m| !self.hidden(p, text(&m["id"]).unwrap_or_default(), "chat"));
        if changed {
            let mut counts = HashMap::new();
            for m in &models {
                *counts.entry(m["name"].clone()).or_insert(0) += 1;
            }
            for m in &mut models {
                if counts[&m["name"]] > 1 {
                    m["name"] = m["id"].clone()
                }
            }
            models.sort_by_cached_key(|m| (rank(&m["source"]), lower(&m["name"]), lower(&m["id"])));
        }
        provider["modelCount"] = json!(models.len());
        provider["models"] = Value::Array(models);
    }
}

fn list(db: &Connection) -> Result<Value> {
    let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut live = HashSet::new();
    let mut accounts = HashSet::new();
    let stale_after = std::env::var("OMNIROUTE_SYNCED_CATALOG_STALE_AFTER_MS")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(2592000000);
    for row in native::rows(
        db,
        "SELECT * FROM provider_connections ORDER BY priority,id",
        [],
    )? {
        let Some(p) = text(&row["provider"]) else {
            continue;
        };
        if row["isActive"] != false {
            accounts.insert(format!("{p}:{}", text(&row["id"]).unwrap_or_default()));
            if items(&CATALOG["authoritative"]).iter().any(|x| x == p)
                && text(&row["syncedModelsAt"])
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|t| {
                        Utc::now().timestamp_millis() - t.timestamp_millis() < stale_after
                    })
            {
                live.insert(p.to_owned());
            }
        }
        groups.entry(p.into()).or_default().extend(connection(&row))
    }
    let nodes = native::rows(db, "SELECT id,name,prefix,type FROM provider_nodes", [])?;
    let settings = dashboard::values(db, "settings")?;
    let blocked = settings
        .get("blockedProviders")
        .map(items)
        .unwrap_or_default();
    for id in items(&CATALOG["anonymous"]).iter().filter_map(text) {
        if !blocked
            .iter()
            .any(|x| x == id || *x == CATALOG["providers"][id]["alias"])
        {
            groups.entry(id.into()).or_default();
        }
    }
    let models = Models::load(db)?;
    let mut providers = vec![];
    for (p, mut connections) in groups {
        let node = nodes.iter().find(|n| n["id"] == p).unwrap_or(&Value::Null);
        let mut provider = CATALOG["providers"]
            .get(&p)
            .cloned()
            .unwrap_or_else(|| dynamic(&p, node));
        if let Some(prefix) = text(&node["prefix"]) {
            provider["prefix"] = json!(prefix)
        }
        connections.sort_by_cached_key(|c| {
            (
                c["isActive"] != true,
                number(&c["priority"]),
                lower(&c["label"]),
            )
        });
        provider["activeConnectionCount"] =
            json!(connections.iter().filter(|c| c["isActive"] == true).count());
        provider["connectionCount"] = json!(connections.len());
        provider["connections"] = Value::Array(connections);
        models.fill(&p, &mut provider);
        providers.push(provider);
    }
    providers.sort_by_cached_key(|p| {
        (
            std::cmp::Reverse(number(&p["activeConnectionCount"])),
            lower(&p["displayName"]),
        )
    });
    let mut refs = vec![];
    let mut stale = vec![];
    let mut hidden = vec![];
    for v in rows(db)? {
        if v["isHidden"] != true && v["isActive"] != false {
            refs.push(json!({"id":v["id"],"name":v["name"],"strategy":v["strategy"],"sortOrder":v["sortOrder"],"stepCount":items(&v["models"]).len(),"version":2}))
        }
        let routes = v["routes"]
            .as_object()
            .into_iter()
            .flat_map(|map| map.iter())
            .filter(|(name, _)| *name != "chat")
            .map(|(name, r)| (name.as_str(), r));
        for (endpoint, plan) in std::iter::once(("chat", &v)).chain(routes) {
            for m in items(&plan["models"]) {
                let Some(model) = text(&m["model"]) else {
                    continue;
                };
                let prefix = text(&m["providerId"]).unwrap_or_default();
                let p = nodes
                    .iter()
                    .find(|n| n["prefix"] == prefix)
                    .and_then(|n| text(&n["id"]))
                    .or_else(|| text(&SPEC["aliases"][prefix]))
                    .unwrap_or(prefix);
                let id = model.split_once('/').map_or(model, |(_, m)| m);
                let mut mark =
                    json!({"comboId":v["id"],"comboName":v["name"],"stepId":m["id"],"model":model});
                if endpoint == "chat"
                    && live.contains(p)
                    && !models
                        .custom
                        .get(p)
                        .is_some_and(|a| items(a).iter().any(|v| v["id"] == id))
                    && !models.synced.iter().any(|(k, a)| {
                        k.split_once(':').is_some_and(|(provider, _)| provider == p)
                            && accounts.contains(k)
                            && items(a).iter().any(|v| v["id"] == id)
                    })
                {
                    stale.push(mark.clone())
                }
                if models.hidden(p, id, endpoint) || models.hidden(prefix, id, endpoint) {
                    mark["endpoint"] = json!(endpoint);
                    hidden.push(mark)
                }
            }
        }
    }
    Ok(
        json!({"schemaVersion":2,"generatedAt":now(),"providers":providers,"comboRefs":refs,"staleComboRefs":stale,"hiddenComboRefs":hidden}),
    )
}
pub(super) async fn options(State(app): State<App>) -> Response {
    app.store
        .run(list)
        .await
        .map(|v| reply(200, v))
        .unwrap_or_else(internal)
}
