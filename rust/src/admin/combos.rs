mod analytics;
mod auto;
mod builder;
mod duplicate;
mod forecast;
mod preview;
mod pricing;
use super::*;
use axum::{
    body::Bytes,
    http::{Uri, header},
};
use chrono::{SecondsFormat, Utc};
use rusqlite::TransactionBehavior;
use std::{collections::HashSet, sync::LazyLock};
mod portable;
mod presets;
mod steps;
pub(crate) use steps::step_id;
mod validate;
static SPEC: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/combo-contract.json")).unwrap()
});
fn items(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn reply(status: u16, value: Value) -> Response {
    (StatusCode::from_u16(status).unwrap(), Json(value)).into_response()
}
fn failure(code: &str, status: u16, details: Value) -> Response {
    let mut error = SPEC["errors"][code].clone();
    if !details.is_null() {
        error["details"] = details;
    }
    let mut response = reply(status, json!({"error":error}));
    response
        .headers_mut()
        .insert("x-request-id", Uuid::new_v4().to_string().parse().unwrap());
    response
}
pub(super) fn routes() -> Router<App> {
    Router::new()
        .merge(analytics::routes())
        .route("/api/combos/decision-preview", post(preview::handle))
        .route("/api/combos/auto", get(auto::get_auto))
        .route("/api/combos/builder/options", get(builder::options))
        .route("/api/combos/export", get(handle))
        .route("/api/combos/duplicate", post(handle))
        .route("/api/combos/import", post(handle))
        .route("/api/combos/presets", post(handle))
}
pub(crate) fn normalize_response(db: &Connection, combo: &mut Value) -> Result<()> {
    let mut stmt = db.prepare("SELECT name FROM combos")?;
    let names = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    steps::normalize(combo, &names);
    Ok(())
}
pub(crate) fn rows(db: &Connection) -> Result<Vec<Value>> {
    let mut all = dashboard::combo_rows(db)?;
    let names = all
        .iter()
        .filter_map(|v| v["name"].as_str().map(String::from))
        .collect();
    for combo in &mut all {
        steps::normalize(combo, &names);
    }
    Ok(all)
}
pub(super) fn detail(db: &Connection, id: &str) -> Result<Response> {
    use rusqlite::OptionalExtension;
    let Some(mut v) = rows(db)?.into_iter().find(|v| v["id"] == id) else {
        return Ok(super::missing());
    };
    let inventory = builder::Models::load(db)?;
    let mut hidden = vec![];
    let mut batch = vec![];
    let mut labels = json!({});
    for step in items(&v["models"]) {
        for cid in step["connectionId"].as_str().into_iter().chain(
            items(&step["allowedConnectionIds"])
                .iter()
                .filter_map(Value::as_str),
        ) {
            if let Some(Some(label))=db.query_row("SELECT coalesce(nullif(display_name,''),name) FROM provider_connections WHERE id=?",[cid],|r|r.get::<_,Option<String>>(0)).optional()?{labels[cid]=json!(label);}
        }
        let Some((prefix, model)) = step["model"].as_str().and_then(|s| s.split_once('/')) else {
            continue;
        };
        let provider = step["providerId"].as_str().unwrap_or(prefix);
        let endpoint = step["endpoint"].as_str().unwrap_or("chat");
        let member = json!({"stepId":step["id"],"model":step["model"],"endpoint":endpoint});
        if inventory.hidden(provider, model, endpoint) {
            hidden.push(member.clone());
        }
        if matches!(provider, "cheaperinference" | "cinf")
            && model.ends_with("-batch")
            && !inventory.synced.iter().any(|(key, models)| {
                key.split(':').next() == Some(provider)
                    && items(models)
                        .iter()
                        .any(|m| m["id"] == model && m["supportedInApi"] == true)
            })
        {
            batch.push(member);
        }
    }
    v["hiddenMembers"] = json!(hidden);
    v["batchOnlyMembers"] = json!(batch);
    v["connectionLabels"] = labels;
    Ok(Json(v).into_response())
}
fn insert(db: &Connection, mut combo: Value) -> Result<Value> {
    let order: i64 = db.query_row(
        "SELECT COALESCE(MAX(sort_order),0)+1 FROM combos",
        [],
        |r| r.get(0),
    )?;
    let stamp = now();
    let id = Uuid::new_v4().to_string();
    combo["id"] = json!(id);
    combo["sortOrder"] = json!(order);
    combo["createdAt"] = json!(stamp);
    combo["updatedAt"] = json!(stamp);
    combo["isHidden"] = json!(false);
    if combo["config"].is_null() {
        combo["config"] = json!({})
    }
    db.execute("INSERT INTO combos(id,name,data,sort_order,created_at,updated_at,context_cache_protection) VALUES(?,?,?,?,?,?,?)",params![id,combo["name"].as_str(),combo.to_string(),order,stamp,stamp,combo["context_cache_protection"]==true])?;
    Ok(combo)
}
fn patch(db: &Connection, id: &str, body: Value) -> Result<Response> {
    let mut data = match validate::parse("update", &body) {
        Ok(v) => v,
        Err(details) => {
            return Ok(failure(
                "COMBO_002",
                400,
                json!({"issues":{"message":"Invalid request","details":details},"firstField":details[0]["field"],"firstMessage":details[0]["message"]}),
            ));
        }
    };
    let mut all = rows(db)?;
    let Some(index) = all.iter().position(|v| v["id"] == id) else {
        return Ok(failure("COMBO_007", 404, json!({"id":id})));
    };
    let current = &all[index];
    let old = current["name"].as_str().unwrap_or_default();
    if old.starts_with("qtSd/") {
        return Ok(failure(
            "COMBO_006",
            409,
            json!({"name":old,"source":"quota-share"}),
        ));
    }
    let name = data["name"].as_str().unwrap_or(old).to_owned();
    if name != old && validate::reserved(&name) {
        return Ok(failure(
            "COMBO_002",
            400,
            json!({"firstField":"name","firstMessage":validate::RESERVED}),
        ));
    }
    if let Some(mode) = data.as_object_mut().unwrap().remove("compressionOverride") {
        let mut config = current["config"].as_object().cloned().unwrap_or_default();
        if mode == "" {
            config.remove("compressionMode");
        } else {
            config.insert("compressionMode".into(), mode);
        }
        data["config"] = Value::Object(config);
    }
    if data["routes"]["chat"].is_object() {
        for field in ["models", "strategy", "config"] {
            data[field] = data["routes"]["chat"]
                .get(field)
                .cloned()
                .unwrap_or_else(|| {
                    if field == "config" {
                        json!({})
                    } else {
                        json!("priority")
                    }
                });
        }
    } else if current["routes"]["chat"].is_object()
        && ["models", "strategy", "config"]
            .iter()
            .any(|k| data.get(k).is_some())
    {
        let mut routes = current["routes"].clone();
        if let Some(more) = data["routes"].as_object() {
            routes.as_object_mut().unwrap().extend(more.clone())
        }
        for k in ["models", "strategy", "config"] {
            if let Some(v) = data.get(k) {
                routes["chat"][k] = v.clone()
            }
        }
        data["routes"] = routes;
    }
    let mut next = current.clone();
    let fields = next.as_object_mut().unwrap();
    if data.get("universal_handoff").is_some() {
        fields.remove("universalHandoff");
    }
    let broaden = data
        .as_object_mut()
        .unwrap()
        .remove("overrideAllowedProviders")
        == Some(json!(true))
        && data.get("allowedProviders").is_none()
        && !items(&current["allowedProviders"]).is_empty();
    for (k, v) in data.as_object().unwrap() {
        if v.is_null() {
            fields.remove(k);
        } else {
            fields.insert(k.clone(), v.clone());
        }
    }
    let mut names: HashSet<_> = all
        .iter()
        .filter_map(|v| v["name"].as_str().map(String::from))
        .collect();
    names.insert(name.clone());
    steps::normalize(&mut next, &names);
    if broaden {
        let mut providers = items(&current["allowedProviders"]).to_vec();
        for step in steps::targets(&next) {
            if let Some(p) = step.get("providerId")
                && !providers.contains(p)
            {
                providers.push(p.clone())
            }
        }
        next["allowedProviders"] = Value::Array(providers);
    }
    if validate::quota(&next) {
        return Ok(failure(
            "COMBO_002",
            400,
            json!({"firstField":"config.nestedComboMode","firstMessage":validate::QUOTA}),
        ));
    }
    let details = steps::tiers(&next);
    if !details.is_empty() {
        return Ok(failure(
            "COMBO_003",
            400,
            json!({"reason":"Invalid composite tiers","details":details}),
        ));
    }
    if let Some(other) = all.iter().find(|v| v["name"] == name && v["id"] != id) {
        return Ok(failure(
            "COMBO_004",
            400,
            json!({"name":name,"conflictingId":other["id"]}),
        ));
    }
    all[index] = next;
    let mut value = all[index].clone();
    if (data.get("models").is_some() || data.get("routes").is_some())
        && let Err(e) = steps::check_graph(&value, &steps::graph(all.iter()))
    {
        let reason = if e.contains("depth") {
            "max-depth-exceeded"
        } else {
            "invalid-graph"
        };
        return Ok(failure(
            "COMBO_005",
            400,
            json!({"comboName":name,"reason":reason}),
        ));
    }
    if let Some(reason) = steps::invariant(&value) {
        return Ok(failure("COMBO_008", 400, json!({"reason":reason})));
    }
    let stamp = now();
    value["updatedAt"] = json!(stamp);
    db.execute(
        "UPDATE combos SET name=?,data=?,updated_at=?,context_cache_protection=? WHERE id=?",
        params![
            name,
            value.to_string(),
            stamp,
            value["context_cache_protection"] == true,
            id
        ],
    )?;
    Ok(reply(200, value))
}
pub(super) async fn handle(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    bytes: Bytes,
) -> Response {
    if app.server.is_none() {
        return unsupported();
    }
    let path = uri.path().rsplit('/').next().unwrap_or_default().to_owned();
    let dir = app.server.as_ref().unwrap().data.clone();
    let result = app
        .store
        .run(move |db| {
            if method == Method::GET {
                return portable::export(db);
            }
            let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
            let input = serde_json::from_slice(&bytes).ok();
            let response = if method == Method::PATCH {
                match input {
                    Some(data) => patch(&tx, &path, data)?,
                    None => failure(
                        "COMBO_001",
                        400,
                        json!({"field":"body","reason":"Invalid JSON body"}),
                    ),
                }
            } else if path == "duplicate" {
                duplicate::apply(&tx, input)?
            } else if path == "presets" {
                presets::apply(&tx, input.unwrap_or_default())?
            } else {
                portable::import(&tx, input)?
            };
            if response.status().is_success() {
                tx.commit()?;
                if let Err(e) = database::pre_write(db, &dir) {
                    eprintln!("Combo backup failed: {e}");
                }
            }
            Ok(response)
        })
        .await;
    result.unwrap_or_else(|_| reply(500, json!({"error":"Combo operation failed"})))
}
