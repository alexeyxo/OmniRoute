use super::*;
use axum::{body::Bytes, extract::Query, http::Method};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, sync::LazyLock};
mod arena;
mod feeds;
mod scores;
pub(crate) use arena::{Arena, start};
pub(crate) use scores::{retired, task_score};

static META: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../schema/intelligence.json"))
        .expect("intelligence metadata")
});

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/intelligence/overrides",
            post(overrides).delete(overrides),
        )
        .route("/api/intelligence/sync", get(sync).post(sync).delete(sync))
}

fn invalid(details: Value) -> Box<Response> {
    Box::new(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{"message":"Invalid request","details":details}})),
        )
            .into_response(),
    )
}

fn parse(bytes: &[u8], sync: bool) -> Result<Value, Box<Response>> {
    let mut input: Value = serde_json::from_slice(bytes)
        .map_err(|_| invalid(json!([{"field":"body","message":"Invalid JSON body"}])))?;
    let mut errors = vec![];
    if !input.is_object() {
        let msg = validation::field(&json!({"type":"object"}), Some(&input)).unwrap_err();
        return Err(invalid(json!([{"field":"","message":msg}])));
    }
    let fields = if sync {
        ["dryRun", "rebuildTier", "syncArenaElo"].map(|key| (key, json!({"type":"boolean"})))
    } else {
        if let Some(name) = input["model"].as_str() {
            input["model"] = json!(name.trim());
        }
        [
            ("model", json!({"type":"string"})),
            (
                "category",
                json!({"enum":["coding","review","planning","analysis","debugging","documentation","default"]}),
            ),
            ("score", json!({"type":"number"})),
        ]
    };
    for (key, schema) in &fields {
        let v = input.get(*key);
        if sync && v.is_none() {
            continue;
        }
        let issue = match validation::field(schema, v) {
            Err(m) => Some(m),
            Ok(v) if *key == "model" && v == "" => Some("model is required".into()),
            Ok(v) if v.as_f64().is_some_and(|n| n < 0.) => Some("score must be >= 0".into()),
            Ok(v) if v.as_f64().is_some_and(|n| n > 1.) => Some("score must be <= 1".into()),
            _ => None,
        };
        if let Some(message) = issue {
            errors.push(json!({"field":key,"message":message}));
        }
    }
    let extras: Vec<_> = input
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| !fields.iter().any(|(name, _)| name == k))
        .collect();
    if !extras.is_empty() {
        let suffix = if extras.len() == 1 { "" } else { "s" };
        errors.push(
            json!({"field":"","keys":extras,"message":format!("Unrecognized key{suffix}: {}",extras.iter().map(|k| format!("{k:?}")).collect::<Vec<_>>().join(", "))}),
        );
    }
    if errors.is_empty() {
        Ok(input)
    } else {
        Err(invalid(json!(errors)))
    }
}

async fn overrides(
    State(app): State<App>,
    method: Method,
    Query(mut q): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Response {
    let score = if method == Method::POST {
        let input = match parse(&body, false) {
            Ok(v) => v,
            Err(r) => return *r,
        };
        for k in ["model", "category"] {
            q.insert(k.into(), input[k].as_str().unwrap().to_owned());
        }
        input["score"].as_f64()
    } else {
        if !q.contains_key("model") || !q.contains_key("category") {
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            for k in ["model", "category"] {
                if let Some(value) = v[k].as_str() {
                    q.insert(k.into(), value.to_owned());
                }
            }
        }
        if ["model", "category"]
            .iter()
            .any(|k| q.get(*k).is_none_or(String::is_empty))
        {
            return *invalid(
                json!([{"field":"model","message":"model is required (query param or JSON body)"},{"field":"category","message":"category is required (query param or JSON body)"}]),
            );
        }
        None
    };
    let model = q["model"].trim().to_lowercase();
    let category = q["category"].trim().to_lowercase();
    app.store.run(move|db|{
        let result=if let Some(score)=score{
            db.execute("INSERT OR REPLACE INTO model_intelligence(model,source,category,score) VALUES(?,'user_override',?,?)",params![model,category,score])?;
            json!({"success":true,"entry":{"model":model,"category":category,"score":score,"source":"user_override","expiresAt":null}})
        }else{
            let n=db.execute("DELETE FROM model_intelligence WHERE model=? AND category=? AND source='user_override'",params![model,category])?;
            json!({"success":true,"deleted":n>0})
        };
        Ok(Json(result).into_response())
    }).await.unwrap_or_else(internal)
}
async fn sync(State(app): State<App>, method: Method, body: Bytes) -> Response {
    if method == Method::DELETE {
        return app
            .store
            .run(|db| {
                db.execute(
                    "DELETE FROM model_intelligence WHERE source='arena_elo'",
                    [],
                )?;
                Ok(
                    Json(json!({"success":true,"message":"Synced intelligence data cleared"}))
                        .into_response(),
                )
            })
            .await
            .unwrap_or_else(internal);
    }
    if method == Method::GET {
        return arena::status(app).await.unwrap_or_else(internal);
    }
    let options = match parse(&body, true) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let dry = options["dryRun"] == true;
    let tier = options["rebuildTier"] == true;
    let mut result = if !tier || options["syncArenaElo"] == true {
        arena::run(&app, dry).await
    } else {
        json!({"success":true})
    };
    if tier {
        match app.store.run(move |db| scores::tiers(db, dry)).await {
            Ok(v) => result["tier"] = v,
            Err(e) => return internal(e),
        }
    }
    let status = if result["success"] == true {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, Json(result)).into_response()
}
