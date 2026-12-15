use super::*;
use axum::{
    body::Bytes,
    extract::Path,
    http::{Method, Uri},
};
use std::collections::HashSet;

const PARAMS: &str = "provider_param_filters";
const ALIASES: &str = "ccDiscoveryAliases";

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/providers/{id}/param-filters",
            get(handle).put(handle).delete(handle),
        )
        .route("/api/providers/{id}/cc-alias", get(handle).put(handle))
}

fn normalize(mut config: Value) -> Value {
    for key in ["block", "allow"] {
        if !config[key].is_array() {
            config[key] = json!([]);
        }
    }
    if !config["autoLearn"].is_boolean() {
        config["autoLearn"] = false.into();
    }
    if let Some(models) = config.get_mut("models").and_then(Value::as_object_mut) {
        models.retain(|_, entry| {
            let Some(fields) = entry.as_object_mut() else {
                return false;
            };
            fields.retain(|_, v| v.as_array().is_some_and(|a| !a.is_empty()));
            !fields.is_empty()
        });
        if models.is_empty() {
            config.as_object_mut().unwrap().remove("models");
        }
    }
    config
}

async fn handle(
    State(app): State<App>,
    Path(id): Path<String>,
    uri: Uri,
    method: Method,
    body: Bytes,
) -> Response {
    let params = uri.path().ends_with("/param-filters");
    let change = if method == Method::PUT {
        let Ok(value) = serde_json::from_slice(&body) else {
            return bad("Invalid JSON body");
        };
        match validation::normalize(if params { "param-filters" } else { "cc-alias" }, value) {
            Ok(v) => Some(v),
            Err(e) => {
                return validation::invalid(vec![json!({"field":"body","message":e.to_string()})]);
            }
        }
    } else {
        None
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let result = if params {
                let id = catalog::provider_id(id.trim());
                if let Some(value) = change {
                    native::put(&tx, PARAMS, id, &normalize(value))?;
                    json!({"success":true})
                } else if method == Method::DELETE {
                    for key in dashboard::values(&tx, PARAMS)?
                        .keys()
                        .filter(|key| catalog::provider_id(key) == id)
                    {
                        tx.execute(
                            "DELETE FROM key_value WHERE namespace=? AND key=?",
                            [PARAMS, key],
                        )?;
                    }
                    json!({"success":true})
                } else {
                    normalize(
                        dashboard::values(&tx, PARAMS)?
                            .remove(id)
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({})),
                    )
                }
            } else {
                let provider = format!("provider:{id}");
                let prefix = format!("model:{id}/");
                if let Some(change) = change {
                    let key = match change.get("modelId").and_then(Value::as_str) {
                        Some(model) => format!("{prefix}{model}"),
                        None => provider,
                    };
                    if change["value"].is_null() {
                        tx.execute(
                            "DELETE FROM key_value WHERE namespace=? AND key=?",
                            [ALIASES, &key],
                        )?;
                    } else {
                        native::put(&tx, ALIASES, &key, &change["value"])?;
                    }
                    json!({"success":true})
                } else {
                    let data = dashboard::values(&tx, ALIASES)?;
                    let models: serde_json::Map<_, _> = data
                        .iter()
                        .filter_map(|(key, v)| {
                            key.strip_prefix(&prefix)
                                .map(|model| (model.to_owned(), v.clone()))
                        })
                        .collect();
                    json!({"provider":data.get(&provider),"models":models})
                }
            };
            tx.commit()?;
            Ok(Json(result).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

// Resolve both levels before mutating the payload. A more specific allow restores only
// an existing value, and never creates a field that wasn't on the outgoing request.
pub fn filter(config: &Value, provider: &str, model: &str, payload: &mut Value) {
    let mut blocked = HashSet::new();
    for levels in [config, &config["models"][model]] {
        for field in levels["block"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            blocked.insert(field);
        }
        for field in levels["allow"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            blocked.remove(field);
        }
    }
    if provider == "openrouter"
        && (payload["provider"]["zdr"] == true || payload["provider"]["quantizations"].is_array())
    {
        blocked.remove("provider");
    }
    if let Some(fields) = payload.as_object_mut() {
        fields.retain(|name, _| !blocked.contains(name.as_str()));
    }
}

#[test]
fn precedence_and_routing_constraints() {
    let config = json!({"block":["a","b","provider"],"allow":["a","absent"],"models":{"x":{"block":["a"],"allow":["b"]}}});
    let mut body = json!({"a":1,"b":2,"provider":{"zdr":true}});
    filter(&config, "openrouter", "x", &mut body);
    assert_eq!(body, json!({"b":2,"provider":{"zdr":true}}));
}
