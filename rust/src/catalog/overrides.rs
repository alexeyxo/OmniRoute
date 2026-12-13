// Keep canonical storage targets separate from user-visible compatible node prefixes.
use super::*;
use axum::http::{HeaderMap, Method};
use rusqlite::Connection;
use std::{collections::BTreeSet, sync::LazyLock};

const KEYS: [&str; 9] = [
    "context_length",
    "max_input_tokens",
    "max_output_tokens",
    "reasoning_efforts",
    "structured_output",
    "tool_calling",
    "vision",
    "attachment",
    "temperature",
];
const TIERS: [&str; 7] = ["none", "low", "medium", "high", "xhigh", "max", "ultra"];
static PREFIXES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../schema/override-prefixes.json")).unwrap()
});
pub(crate) fn provider(name: &str) -> &str {
    PREFIXES["aliases"]
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or(name)
}
static EDGE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[\s\pZ\p{Cc}\p{Cf}]+|[\s\pZ\p{Cc}\p{Cf}]+$").unwrap());
#[derive(Default)]
struct Nodes {
    ids: BTreeSet<String>,
    targets: BTreeMap<String, String>,
    display: BTreeMap<String, String>,
    ambiguous: BTreeSet<String>,
}
impl Nodes {
    fn load(db: &Connection) -> Result<Self> {
        let mut index = Self::default();
        for node in native::rows(db,"SELECT id,prefix FROM provider_nodes WHERE type IN ('openai-compatible','anthropic-compatible')
            ORDER BY type='openai-compatible' DESC,id",[])?{
            let id=node["id"].as_str().unwrap();
            index.ids.insert(id.to_owned());
            let Some(raw)=node["prefix"].as_str()else{continue};
            let name=raw.trim();
            if name.is_empty()||PREFIXES["reserved"].as_array().unwrap().contains(&json!(name))||index.targets.contains_key(name){continue}
            if raw!=name{index.ambiguous.insert(name.to_string());continue}
            index.ambiguous.remove(name);
            index.targets.insert(name.to_owned(),id.to_owned());
            index.display.insert(id.to_owned(),name.to_owned());
        }
        Ok(index)
    }
    fn resolve<'a>(&'a self, raw: &'a str) -> Option<(&'a str, &'a str)> {
        let (p, m) = raw.trim().split_once('/')?;
        let (p, m) = (p.trim(), m.trim());
        if p.is_empty() || m.is_empty() || self.ids.contains(p) || self.ambiguous.contains(p) {
            return None;
        }
        let provider = self
            .targets
            .get(p)
            .map(String::as_str)
            .or_else(|| PREFIXES["aliases"].get(p)?.as_str())
            .unwrap_or(p);
        Some((provider, m))
    }
}
fn values(db: &Connection) -> Result<Vec<Value>> {
    let mut entries = native::rows(
        db,
        "SELECT provider,model_id,override_key AS key,override_value AS value,refreshed_at
        FROM model_capability_overrides ORDER BY refreshed_at DESC",
        [],
    )?;
    entries.retain_mut(|row| {
        let Some(v) = row["value"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            return false;
        };
        let valid = match row["key"].as_str().unwrap_or_default() {
            "reasoning_efforts" => v.as_array().is_some_and(|list| {
                !list.is_empty()
                    && list
                        .iter()
                        .all(|item| item.as_str().is_some_and(|s| TIERS.contains(&s)))
                    && list
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<BTreeSet<_>>()
                        .len()
                        == list.len()
            }),
            "max_input_tokens" | "max_output_tokens" => v.as_u64().is_some_and(|n| n > 0),
            key => KEYS[4..].contains(&key) && v.is_boolean(),
        };
        row["value"] = v;
        valid
    });
    entries.extend(native::rows(
        db,
        "SELECT provider,model_id,'context_length' AS key,real_context AS value,refreshed_at
        FROM model_context_overrides WHERE real_context>0 ORDER BY refreshed_at DESC",
        [],
    )?);
    Ok(entries)
}
pub(crate) fn load(db: &Connection) -> Result<BTreeMap<String, Value>> {
    let mut overrides = BTreeMap::new();
    for v in values(db)? {
        let key = format!(
            "{}/{}",
            v["provider"].as_str().unwrap(),
            v["modelId"].as_str().unwrap()
        );
        overrides.entry(key).or_insert(json!({}))[v["key"].as_str().unwrap()] = v["value"].clone();
    }
    Ok(overrides)
}
pub(super) fn apply(row: &mut Value, data: &Value) {
    for (key, v) in data.as_object().into_iter().flatten() {
        match key.as_str() {
            "context_length" => {
                row[key] = v.clone();
                row["max_input_tokens"] = v.clone();
            }
            "max_input_tokens" | "max_output_tokens" => row[key] = v.clone(),
            "reasoning_efforts" => {
                for f in ["reasoning", "thinking", "supportsThinking"] {
                    row["capabilities"][f] = json!(true)
                }
                row["capabilities"]["effort_tiers"] = v.clone();
            }
            "vision"
                if row["input_modalities"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!("image"))) => {}
            "vision" if v == true => {
                row["input_modalities"] = json!(["text", "image"]);
                row["output_modalities"] = json!(["text"]);
                row["capabilities"]["vision"] = json!(true);
                for k in ["audio_input", "file_input", "video_input"] {
                    row["capabilities"][k] = json!(false)
                }
            }
            _ => row["capabilities"][key] = v.clone(),
        }
    }
}
fn list(db: &Connection, nodes: &Nodes) -> Result<Response> {
    let mut rows = values(db)?;
    rows.retain_mut(|v| {
        let p = v["provider"].as_str().unwrap();
        let name = match nodes.display.get(p) {
            Some(name) => name.as_str(),
            None if nodes.ids.contains(p) => return false,
            _ => p,
        }
        .to_owned();
        v["target"] = json!(format!("{name}/{}", v["modelId"].as_str().unwrap()));
        v["provider"] = json!(name);
        true
    });
    rows.sort_by(|a, b| b["refreshedAt"].as_str().cmp(&a["refreshedAt"].as_str()));
    Ok(Json(json!({"overrides":rows})).into_response())
}
fn invalid(msg: Value) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error":msg}))).into_response()
}
fn kind(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Object(_)) => "object",
        Some(Value::Array(_)) => "array",
    }
}
fn wrong(expected: &str, v: Option<&Value>, path: &[&str]) -> Value {
    json!({"expected":expected,"code":"invalid_type","path":path,"message":format!("Invalid input: expected {expected}, received {}",kind(v))})
}
fn efforts(text: &str) -> Result<Value, String> {
    if text.contains(['،', '、', '︐', '︑', '﹐', '﹑', '，', '､']) {
        return Err("reasoning_efforts must use English commas".into());
    }
    let mut out = vec![];
    for part in text.split(',') {
        let tier = EDGE.replace_all(part, "").to_lowercase();
        if tier.is_empty() {
            return Err("reasoning_efforts contains an empty item".into());
        }
        if !TIERS.contains(&tier.as_str()) {
            return Err(format!("Unsupported reasoning effort: {tier}"));
        }
        if out.contains(&tier) {
            return Err(format!("Duplicate reasoning effort: {tier}"));
        }
        out.push(tier);
    }
    Ok(json!(out))
}
fn numeric(raw: &Value) -> Result<Value, Value> {
    let n = match raw.get("value") {
        Some(Value::Bool(flag)) => Some(u8::from(*flag) as f64),
        Some(Value::Null) => Some(0.),
        Some(Value::String(t)) if t.trim().is_empty() => Some(0.),
        Some(Value::String(t)) => t.trim().parse().ok(),
        _ => raw["value"].as_f64(),
    };
    let Some(n) = n.filter(|n| n.is_finite()) else {
        return Err(
            json!({"expected":"number","code":"invalid_type","received":"NaN","path":["value"],"message":"Invalid input: expected number, received NaN"}),
        );
    };
    if n.fract() != 0. {
        return Err(
            json!({"expected":"int","format":"safeint","code":"invalid_type","path":["value"],"message":"Invalid input: expected int, received number"}),
        );
    }
    if n <= 0. {
        return Err(
            json!({"origin":"number","code":"too_small","minimum":0,"inclusive":false,"path":["value"],"message":"Too small: expected number to be >0"}),
        );
    }
    if n > 9007199254740991. {
        return Err(
            json!({"origin":"int","code":"too_big","maximum":9007199254740991_i64,"inclusive":true,"path":["value"],"message":"Too big: expected int to be <=9007199254740991"}),
        );
    }
    Ok(json!(n as i64))
}
fn validate(raw: &Value) -> Result<Value, Value> {
    if !raw.is_object() {
        return Err(json!([wrong("object", Some(raw), &[])]));
    }
    let key = raw["key"].as_str().unwrap_or_default();
    if !KEYS.contains(&key) {
        return Err(
            json!([{"code":"invalid_union","errors":[],"note":"No matching discriminator","discriminator":"key","options":KEYS,"path":["key"],"message":format!("Invalid discriminator value. Expected '{}'",KEYS.join("' | '"))}]),
        );
    }
    let mut issues = vec![];
    match raw["target"].as_str(){
        None=>issues.push(wrong("string",raw.get("target"),&["target"])),
        Some(s) if s.encode_utf16().count()<3=>issues.push(json!({"origin":"string","code":"too_small","minimum":3,"inclusive":true,"path":["target"],"message":"Too small: expected string to have >=3 characters"})),
        _=>{}
    }
    let val = &raw["value"];
    let result = match key {
        "context_length" | "max_input_tokens" | "max_output_tokens" => numeric(raw),
        "reasoning_efforts" => match val.as_str() {
            None => Err(wrong("string", raw.get("value"), &["value"])),
            Some(t) => {
                efforts(t).map_err(|m| json!({"code":"custom","path":["value"],"message":m}))
            }
        },
        _ if val.is_boolean() => Ok(val.clone()),
        _ if val == "true" || val == "false" => Ok(json!(val == "true")),
        _ => Err(
            json!({"code":"invalid_union","errors":[[wrong("boolean",raw.get("value"),&[])],[{"code":"invalid_value","values":["true","false"],"path":[],"message":"Invalid option: expected one of \"true\"|\"false\""}]],"path":["value"],"message":"Invalid input"}),
        ),
    };
    match result {
        Ok(v) if issues.is_empty() => return Ok(v),
        Err(issue) => issues.push(issue),
        _ => {}
    }
    Err(Value::Array(issues))
}
pub(super) async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    Query(q): Query<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let body: Value = if method == Method::PATCH {
        let Ok(mut raw) = serde_json::from_slice::<Value>(&bytes) else {
            return invalid(json!("Invalid JSON body"));
        };
        raw["value"] = match validate(&raw) {
            Ok(v) => v,
            Err(issues) => return invalid(issues),
        };
        raw
    } else {
        json!(q)
    };
    app.store.run(move |db|{
        let tx=db.unchecked_transaction()?;
        let nodes=Nodes::load(&tx)?;
        let key=body["key"].as_str().unwrap_or_default();
        let target=nodes.resolve(body["target"].as_str().unwrap_or_default());
        if method==Method::DELETE{
            let Some((p,m))=target.filter(|_|KEYS.contains(&key))else{return Ok(invalid(json!("target and key are required; target must be a valid model override target")))};
            if key=="context_length"{
                tx.execute("DELETE FROM model_context_overrides WHERE provider=? AND model_id=?",[p,m])?;
            }else{
                tx.execute("DELETE FROM model_capability_overrides WHERE provider=? AND model_id=? AND override_key=?",[p,m,key])?;
            }
        }else if method==Method::PATCH{
            let Some((p,m))=target else{return Ok(invalid(json!("Invalid or ambiguous model capability override target")))};
            if key=="context_length"{
                tx.execute("INSERT OR REPLACE INTO model_context_overrides(provider,model_id,real_context,source) VALUES(?,?,?,'manual')",params![p,m,body["value"].as_i64()])?;
            }else{
                tx.execute("INSERT OR REPLACE INTO model_capability_overrides(provider,model_id,override_key,override_value) VALUES(?,?,?,?)",params![p,m,key,body["value"].to_string()])?;
            }
        }
        let response=list(&tx,&nodes)?;
        tx.commit()?;
        Ok(response)
    }).await.unwrap_or_else(internal)
}
