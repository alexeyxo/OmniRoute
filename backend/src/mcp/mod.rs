// The dashboard advertises the original registry. Runtime tools also include
// the memory and skills extensions. The caller cannot grant itself scopes.
mod compress;
mod data;
mod extra;
mod run;
pub(crate) mod selection;
mod speed;
use super::*;
use agents::{rpc, rpc_error};
use native::rows;
pub use run::RouteInfo;
pub(crate) use run::agent_chat;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/mcp-catalog.json"))
        .expect("embedded MCP catalog")
});
fn definitions() -> &'static [Value] {
    CATALOG["catalog"].as_array().unwrap()
}
pub fn scopes() -> Vec<String> {
    let config = env::var("OMNIROUTE_MCP_SCOPES").unwrap_or_else(|_| {
        if env::var("OMNIROUTE_MCP_ENFORCE_SCOPES").as_deref() == Ok("true") {
            String::new()
        } else {
            "read:health,read:combos,read:usage,read:models,read:quota,read:cache,read:skills"
                .into()
        }
    });
    config
        .split([',', ' '])
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_owned())
        .collect()
}
pub fn privileged() -> bool {
    scopes().iter().any(|s| {
        !s.starts_with("read:") || matches!(s.as_str(), "read:memory" | "read:compression")
    })
}
fn allowed(t: &Value, permissions: &[String]) -> bool {
    t["scopes"].as_array().unwrap().iter().all(|scope| {
        permissions
            .iter()
            .any(|p| p == "*" || p == scope.as_str().unwrap())
    })
}
pub fn dashboard() -> Value {
    let list = definitions()
        .iter()
        .filter(|t| t.get("phase").is_some())
        .cloned()
        .map(|mut t| {
            t.as_object_mut().unwrap().remove("inputSchema");
            t
        })
        .collect::<Vec<_>>();
    json!({"total":list.len(),"mappedTotal":list.len(),"tools":list})
}
#[derive(Clone)]
pub(crate) struct Caller {
    pub owner: String,
    pub scopes: Vec<String>,
}
impl Caller {
    pub fn compression(owner: String, scopes: &Value) -> Self {
        let scopes = scopes
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| matches!(*s, "read:compression" | "write:compression"))
            .map(str::to_owned)
            .collect();
        Self { owner, scopes }
    }
    pub fn master() -> Self {
        Self::compression(
            "env-key".into(),
            &json!(["read:compression", "write:compression"]),
        )
    }
}
fn permitted(t: &Value, caller: Option<&Caller>) -> bool {
    caller.is_none_or(|c| {
        t["name"]
            .as_str()
            .is_some_and(|s| s.starts_with("omniroute_ccr_"))
            && allowed(t, &c.scopes)
    })
}
pub fn tools() -> Vec<Value> {
    scoped_tools(None)
}
pub(crate) fn scoped_tools(caller: Option<&Caller>) -> Vec<Value> {
    let permissions = scopes();
    definitions()
        .iter()
        .filter(|t| allowed(t, &permissions) && permitted(t, caller))
        .cloned()
        .collect()
}
fn valid(v: &Value, s: &Value, limit: u64) -> bool {
    if s["enum"].as_array().is_some_and(|items| !items.contains(v)) {
        return false;
    }
    match s["type"].as_str() {
        Some("object") => v.as_object().is_some_and(|obj| {
            if let Some(fields) = s["properties"].as_object() {
                s["required"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .all(|k| obj.contains_key(k.as_str().unwrap()))
                    && obj
                        .iter()
                        .all(|(k, v)| fields.get(k).is_some_and(|f| valid(v, f, limit)))
            } else {
                true
            }
        }),
        Some("array") => v.as_array().is_some_and(|a| {
            a.len() >= s["minItems"].as_u64().unwrap_or(0) as usize
                && a.len() <= s["maxItems"].as_u64().unwrap_or(4096).min(4096) as usize
                && a.iter().all(|v| valid(v, &s["items"], limit))
        }),
        Some("string") => v.as_str().is_some_and(|text| {
            let len = text.encode_utf16().count() as u64;
            len >= s["minLength"].as_u64().unwrap_or(0)
                && len <= s["maxLength"].as_u64().unwrap_or(limit)
        }),
        Some("boolean") => v.is_boolean(),
        Some(kind @ ("integer" | "number")) => v.as_f64().is_some_and(|n| {
            (kind != "integer" || v.is_i64() || v.is_u64())
                && s["exclusiveMinimum"].as_f64().is_none_or(|bound| n > bound)
                && n >= s["minimum"].as_f64().unwrap_or(0.)
                && n <= s["maximum"].as_f64().unwrap_or(f64::MAX)
        }),
        _ => false,
    }
}
fn ccr_args(args: &mut Value) -> bool {
    if args["hash"]
        .as_str()
        .is_some_and(|s| s.len() != 24 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        || args["content"]
            .as_str()
            .is_some_and(|s| s.len() > 2 * 1024 * 1024)
    {
        return false;
    }
    if let Some(text) = args["contentType"].as_str() {
        if text.trim().is_empty() {
            return false;
        }
        args["contentType"] = text.trim().into();
    }
    true
}
pub async fn call(
    app: App,
    snapshot: Arc<Snapshot>,
    id: &Value,
    params: &Value,
    caller: Option<&Caller>,
) -> Response {
    let name = params["name"].as_str().unwrap_or_default();
    let mut args = params.get("arguments").cloned().unwrap_or(json!({}));
    let start = std::time::Instant::now();
    let definition = definitions().iter().find(|t| t["name"] == name);
    let hash = hex::encode(Sha256::digest(args.to_string()));
    let mut error_code: Option<&str> = None;
    let (response, success) = match definition {
        None => (rpc_error(id, -32602, "Unknown tool"), false),
        Some(t) if !allowed(t, &scopes()) || !permitted(t, caller) => {
            (rpc_error(id, -32003, "Missing required MCP scope"), false)
        }
        Some(t)
            if (name.starts_with("omniroute_ccr_") && !ccr_args(&mut args))
                || !valid(
                    &args,
                    &t["inputSchema"],
                    if name == "omniroute_ccr_store" {
                        2_097_152
                    } else {
                        1_048_576
                    },
                ) =>
        {
            (rpc_error(id, -32602, "Invalid tool arguments"), false)
        }
        Some(t) => {
            for (key, field) in t["inputSchema"]["properties"].as_object().unwrap() {
                if args.get(key).is_none()
                    && let Some(default) = field.get("default")
                {
                    args[key] = default.clone();
                }
            }
            let short = name.trim_start_matches("omniroute_");
            let result = if short.starts_with("ccr_") {
                let owner = caller.map_or(compression::ccr::ANON, |c| c.owner.as_str());
                compression::ccr::invoke(&app, owner, short, args).await
            } else {
                run::invoke(&app, snapshot, short, args).await
            };
            let ok = result.is_ok();
            let audit_ok = result.as_ref().is_ok_and(|v| match short {
                "ccr_inspect" => v["found"] == true,
                "ccr_retrieve" if v.get("error").is_some() => {
                    error_code = Some(if v["found"] == false {
                        "NOT_FOUND"
                    } else {
                        "INVALID_QUERY"
                    });
                    false
                }
                _ => true,
            });
            let text = match result {
                Ok(v) => v.to_string(),
                Err(e) => {
                    eprintln!("MCP {name}: {e}");
                    "Tool failed. Check the arguments and server configuration.".into()
                }
            };
            (
                rpc(
                    id,
                    json!({"content":[{"type":"text","text":text}],"isError":!ok}),
                ),
                audit_ok,
            )
        }
    };
    let tool = definition.map_or("unknown", |t| t["name"].as_str().unwrap());
    let elapsed = start.elapsed().as_millis() as u64;
    let owner = caller.map(|c| c.owner.clone());
    if let Err(e)=app.store.run(move|db|{
        db.execute(
            "INSERT INTO mcp_tool_audit(tool_name,input_hash,duration_ms,success,api_key_id,error_code) VALUES(?,?,?,?,?,?)",
            params![tool,hash,elapsed,success,owner,error_code],
        )?;
        Ok(())
    }).await {eprintln!("MCP audit failed: {e}");}
    response
}
#[test]
fn catalog_and_validation() {
    let scopes = vec!["read:health".to_string()];
    let get = |n: &str| definitions().iter().find(|t| t["name"] == n).unwrap();
    assert_eq!(dashboard()["total"], 45);
    assert_eq!(definitions().len(), 52);
    let rotate = get("omniroute_oneproxy_rotate");
    assert!(!allowed(rotate, &scopes));
    assert!(allowed(rotate, &["read:proxies".to_owned()]));
    assert!(!valid(
        &json!({"strategy":"unsupported"}),
        &rotate["inputSchema"],
        1_048_576
    ));
    assert!(!allowed(get("omniroute_cache_flush"), &scopes));
    assert!(!allowed(get("omniroute_simulate_route"), &scopes));
    let route = &get("omniroute_route_request")["inputSchema"];
    assert!(valid(
        &json!({"model":"test","messages":[{"role":"user","content":"text"}]}),
        route,
        1_048_576
    ));
    assert!(!valid(
        &json!({"model":"test","messages":[{"role":"user"}]}),
        route,
        1_048_576
    ));
    assert!(!valid(
        &json!({"model":"test","messages":[],"_meta":{"scopes":["*"]}}),
        route,
        1_048_576
    ));
}
