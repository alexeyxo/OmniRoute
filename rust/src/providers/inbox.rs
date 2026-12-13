use super::*;
use axum::http::HeaderMap;
use rusqlite::{Connection, OptionalExtension};
use std::sync::LazyLock;

static FREE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/free-models.json"))
        .expect("free models catalog")
});

fn positive_price(v: &Value, depth: u8) -> bool {
    if depth > 4 {
        return false;
    }
    match v {
        Value::Object(map) => map.iter().any(|(k, v)| {
            !matches!(
                k.as_str(),
                "discount" | "multiplier" | "coefficient" | "prompt_tokens_threshold" | "threshold"
            ) && positive_price(v, depth + 1)
        }),
        Value::Array(items) => items.iter().any(|v| positive_price(v, depth + 1)),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .is_ok_and(|n| n.is_finite() && n > 0.0),
        _ => v.as_f64().is_some_and(|v| v > 0.0),
    }
}
pub(crate) fn free(provider: &str, id: &str, raw: &Value) -> bool {
    let canonical = FREE["aliases"][provider].as_str().unwrap_or(provider);
    let known = FREE["catalog"][canonical].as_array();
    if raw.is_object() {
        // newModelsInbox passes isFree as an explicit boolean, including false
        // when a provider supplies no flag. A positive quoted price wins.
        let pricing = &raw["pricing"];
        if raw["isFree"] != true
            || (pricing.is_object()
                && (positive_price(pricing, 0)
                    || ["free", "is_free", "isFree"]
                        .iter()
                        .any(|k| pricing[*k] == false)))
        {
            return false;
        }
        return known.is_some() || canonical == "siliconflow";
    }
    (canonical == "siliconflow" && id.ends_with(":free"))
        || known.is_some_and(|ids| id.ends_with(":free") || ids.iter().any(|item| item == id))
}

pub(super) fn observe(db: &Connection, provider: &str, items: &[Value]) -> Result<()> {
    let provider = provider.trim();
    if provider.is_empty() || items.is_empty() {
        return Ok(());
    }
    let initial: bool = db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM seen_models WHERE provider=?)",
        [provider],
        |r| r.get(0),
    )?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut insert=db.prepare("INSERT OR IGNORE INTO seen_models(provider,model_id,is_free,first_seen_at,acknowledged_at) VALUES(?,?,?,?,?)")?;
    for raw in items {
        if let Some(id) = raw["id"]
            .as_str()
            .or_else(|| raw.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            insert.execute(params![
                provider,
                id,
                free(provider, id, raw),
                now,
                initial.then_some(&now)
            ])?;
        }
    }
    Ok(())
}

fn display_name(db: &Connection, provider: &str) -> Result<String> {
    if let Some(name) = FREE["names"][provider].as_str() {
        return Ok(name.to_owned());
    }
    let node=db.query_row("SELECT coalesce(nullif(trim(name),''),nullif(trim(prefix),''),id) FROM provider_nodes WHERE id=?",[provider],|r|r.get::<_,String>(0)).optional()?;
    Ok(node.unwrap_or_else(|| {
        if provider.starts_with("openai-compatible-chat-")
            || provider.starts_with("openai-compatible-responses-")
        {
            "Compatible (openai)"
        } else if provider.starts_with("anthropic-compatible-cc-") {
            "CC Compatible"
        } else if provider.starts_with("anthropic-compatible-") {
            "Compatible (anthropic)"
        } else {
            provider
        }
        .to_string()
    }))
}
fn unseen(db: &Connection) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let total: i64 = tx.query_row(
        "SELECT count(*) FROM seen_models WHERE acknowledged_at IS NULL",
        [],
        |r| r.get(0),
    )?;
    let mut groups = Vec::<Value>::new();
    let mut by_provider = BTreeMap::new();
    let mut query=tx.prepare("SELECT provider,model_id,is_free,first_seen_at FROM seen_models WHERE acknowledged_at IS NULL ORDER BY first_seen_at DESC,provider,model_id LIMIT 500")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let provider: String = row.get(0)?;
        let index = if let Some(&i) = by_provider.get(&provider) {
            i
        } else {
            let name = display_name(&tx, &provider)?;
            let i = groups.len();
            groups.push(json!({"provider":provider,"providerName":name,"models":[]}));
            by_provider.insert(provider, i);
            i
        };
        groups[index]["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"modelId":row.get::<_,String>(1)?,
        "isFree":row.get::<_,i64>(2)?==1,"firstSeenAt":row.get::<_,String>(3)?}));
    }
    Ok(json!({"totalUnseen":total,"groups":groups}))
}
pub(super) async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    if uri.path() == "/api/free-models" {
        return Json(json!({"models":FREE["models"]})).into_response();
    }
    app.store
        .run(move |db| Ok(Json(unseen(db)?).into_response()))
        .await
        .unwrap_or_else(internal)
}
fn invalid(message: &str, issues: Vec<Value>) -> Response {
    let mut result = json!({"error":{"message":message,"type":"invalid_request"},"requestId":uuid::Uuid::new_v4().to_string()});
    if !issues.is_empty() {
        result["error"]["details"] = json!(issues);
    }
    (StatusCode::BAD_REQUEST, Json(result)).into_response()
}
fn wrong_type(path: &str, expected: &str, value: Option<&Value>) -> Value {
    let kind = match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Object(_)) => "object",
        Some(Value::Array(_)) => "array",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Bool(_)) => "boolean",
    };
    json!({"path":path,"message":format!("Invalid input: expected {expected}, received {kind}")})
}
fn issues(data: &Value) -> Vec<Value> {
    let Some(map) = data.as_object() else {
        return vec![wrong_type("", "object", Some(data))];
    };
    let mut errors = vec![];
    if let Some(all) = data.get("all")
        && !all.is_boolean()
    {
        errors.push(wrong_type("all", "boolean", Some(all)));
    }
    if let Some(models) = data.get("models") {
        if let Some(items) = models.as_array() {
            for (i, item) in items.iter().enumerate() {
                if !item.is_object() {
                    errors.push(wrong_type(&format!("models.{i}"), "object", Some(item)));
                    continue;
                }
                for (key, max) in [("provider", 200), ("modelId", 500)] {
                    let path = format!("models.{i}.{key}");
                    match item[key].as_str(){
                        None=>errors.push(wrong_type(&path,"string",item.get(key))),
                        Some("")=>errors.push(json!({"path":path,"message":"Too small: expected string to have >=1 characters"})),
                        Some(s) if s.encode_utf16().count()>max=>errors.push(json!({"path":path,"message":format!("Too big: expected string to have <={max} characters")})),
                        _=>{}
                    }
                }
            }
            if items.len() > 1000 {
                errors.push(json!({"path":"models","message":"Too big: expected array to have <=1000 items"}));
            }
        } else {
            errors.push(wrong_type("models", "array", Some(models)));
        }
    }
    let extra = map
        .keys()
        .filter(|k| !matches!(k.as_str(), "models" | "all"))
        .map(|s| format!("{s:?}"))
        .collect::<Vec<_>>();
    if !extra.is_empty() {
        let plural = if extra.len() == 1 { "" } else { "s" };
        let list = extra.join(", ");
        errors.push(json!({"path":"","message":format!("Unrecognized key{plural}: {list}")}));
    }
    errors
}
pub(super) async fn acknowledge(
    State(app): State<App>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let data = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        v
    } else {
        return invalid("Invalid JSON body", vec![]);
    };
    let errors = issues(&data);
    if !errors.is_empty() {
        return invalid("Invalid request body", errors);
    }
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        let now=chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true);
        let n=if let Some(models)=data["models"].as_array() && data["all"]!=true{
            let mut count=0;
            let mut update=tx.prepare("UPDATE seen_models SET acknowledged_at=? WHERE provider=? AND model_id=? AND acknowledged_at IS NULL")?;
            for v in models{count+=update.execute(params![now,v["provider"].as_str(),v["modelId"].as_str()])?;}
            count
        }else{tx.execute("UPDATE seen_models SET acknowledged_at=? WHERE acknowledged_at IS NULL",[now])?};
        tx.commit()?;
        Ok(Json(json!({"ok":true,"acknowledged":n})).into_response())
    }).await.unwrap_or_else(internal)
}
