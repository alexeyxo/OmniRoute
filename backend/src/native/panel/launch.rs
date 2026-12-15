use super::*;
use keys::secret::fingerprint;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/launch/providers", get(handle))
        .route("/api/launch/capabilities", get(handle))
        .route("/api/launch/sessions", post(handle))
        .route(
            "/api/launch/sessions/{id}",
            axum::routing::patch(handle).delete(handle),
        )
        .route("/api/launch/sessions/{id}/usage", get(handle))
}
fn connected(db: &Connection) -> Result<Response> {
    let blocked = getv(db, "settings", "blockedProviders")?;
    let blocked: BTreeSet<_> = blocked
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut providers = std::collections::BTreeMap::<String, BTreeSet<String>>::new();
    let catalog = &billing::PUBLIC["launchProviders"];
    let mut statement = db.prepare(
        "SELECT DISTINCT c.provider, nullif(n.prefix,'')
        FROM provider_connections c LEFT JOIN provider_nodes n ON n.id=c.provider
        WHERE coalesce(c.is_active,1)=1 AND c.provider!=''
        AND (lower(trim(coalesce(c.test_status,''))) NOT IN ('expired','banned','credits_exhausted')
             OR (c.provider='openrouter' AND lower(trim(c.test_status))='credits_exhausted'))",
    )?;
    let connections = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    for row in connections {
        let (raw, node) = row?;
        if blocked.contains(raw.as_str()) {
            continue;
        }
        let (id, prefixes) = if let Some(prefix) = node {
            (prefix.clone(), vec![prefix])
        } else if let Some(entry) = catalog.get(&raw) {
            // Registered keyless providers are not connected accounts.
            let Some(id) = entry["id"].as_str() else {
                continue;
            };
            (
                id.to_owned(),
                serde_json::from_value(entry["prefixes"].clone())?,
            )
        } else {
            (raw.clone(), vec![raw])
        };
        if !prefixes.iter().any(|p| blocked.contains(p.as_str())) {
            providers.entry(id).or_default().extend(prefixes);
        }
    }
    let prefixes: BTreeSet<_> = providers.values().flatten().collect();
    let entries: Vec<_> = providers
        .iter()
        .map(|(id, p)| json!({"id":id,"prefixes":p}))
        .collect();
    ok(json!({"providers":entries,"prefixes":prefixes}))
}
fn random<const N: usize>() -> String {
    data_encoding::BASE32_NOPAD
        .encode(&{
            let mut b = [0u8; N];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut b);
            b
        })
        .to_ascii_lowercase()
}
fn valid_view(v: &Value) -> bool {
    let Some(a) = v["ids"].as_array() else {
        return false;
    };
    let mut seen = BTreeSet::new();
    a.len() <= 5000
        && a.iter().all(|id| {
            id.as_str()
                .is_some_and(|s| (1..=512).contains(&s.len()) && seen.insert(s))
        })
        && v["hash"] == fingerprint(&v["ids"].to_string())
        && v.get("serve").is_none_or(|o| {
            o.as_object().is_some_and(|m| {
                m.iter()
                    .all(|(k, x)| k == "shape" && (x == "openai" || x == "codex"))
            })
        })
}
fn view(v: &Value) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    json!({"hash":v["hash"],"count":v["ids"].as_array().map(Vec::len),"serve":v["serve"]})
}
fn iso(t: i64) -> String {
    chrono::DateTime::from_timestamp_millis(t)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn mint(db: &Connection, v: &Value, parent: &str, key: &str) -> Result<Response> {
    let tool = v["tool"]
        .as_str()
        .or_else(|| v["toolId"].as_str())
        .unwrap_or_default();
    let ttl = v.get("ttlSec").map_or(900, |x| x.as_i64().unwrap_or(0));
    let Some(fields) = v.as_object() else {
        return fail(400, "Invalid request body");
    };
    if !fields.keys().all(|k| {
        matches!(
            k.as_str(),
            "tool" | "toolId" | "view" | "ttlSec" | "sessionTag" | "metadata" | "specVersion"
        )
    }) || v.get("specVersion").is_some_and(|x| x != 1)
        || ["tool", "toolId"]
            .iter()
            .any(|k| v.get(k).is_some_and(|x| x != tool))
        || !(60..=3600).contains(&ttl)
        || !regex::Regex::new("^[a-z0-9][a-z0-9._-]{0,63}$")?.is_match(tool)
        || v.get("view").is_some_and(|x| !valid_view(x))
    {
        return fail(400, "Invalid launch session");
    }
    let id = random::<16>();
    let token = format!("olx_{id}_{}", random::<32>());
    let tag = v.get("sessionTag").map_or_else(
        || format!("launch:{tool}:{id}"),
        |x| x.as_str().unwrap_or_default().to_string(),
    );
    if !regex::Regex::new("^[A-Za-z0-9._:/=-]{1,128}$")?.is_match(&tag) {
        return fail(400, "Invalid session tag");
    }
    let now = chrono::Utc::now().timestamp_millis();
    let exp = iso(now + 1000 * ttl);
    let mut spec = json!({"specVersion":1,"toolId":tool});
    if let Some(s) = v["view"].get("spec") {
        spec["view"] = s.clone()
    }
    db.execute("UPDATE launch_sessions SET secret_hash=NULL WHERE expires_at<=? AND secret_hash IS NOT NULL",[iso(now)])?;
    db.execute(
        "DELETE FROM launch_sessions WHERE coalesce(revoked_at,expires_at)<?",
        [iso(now - 2592000000)],
    )?;
    db.execute("INSERT INTO launch_sessions(id,secret_hash,parent_key_id,parent_credential_hash,tool_id,session_tag,ttl_seconds,created_at,expires_at,last_seen_at,view_json,spec_json,attribution_json,preset) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",params![id,fingerprint(&token),parent,fingerprint(key),tool,tag,ttl,iso(now),exp,iso(now),v.get("view").map(Value::to_string),spec.to_string(),v.get("metadata").map(Value::to_string),v["metadata"]["preset"].as_str()])?;
    status(
        201,
        json!({"sessionId":id,"token":token,"toolId":tool,"sessionTag":tag,"expiresAt":exp,"ttlSec":ttl,"specVersion":1,"anonymous":false,"view":view(&v["view"])}),
    )
}
async fn handle(
    State(app): State<App>,
    uri: Uri,
    Path(params): Path<Params>,
    m: Method,
    h: HeaderMap,
    policy: Option<axum::Extension<keys::Policy>>,
    b: Bytes,
) -> Response {
    let key = h
        .get("authorization")
        .and_then(|x| x.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .or_else(|| h.get("x-api-key")?.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let Some(axum::Extension(p)) = policy else {
        return (StatusCode::UNAUTHORIZED,[("cache-control","no-store")],Json(json!({"error":{"message":"Invalid or missing credential","type":"authentication_error","code":"invalid_api_key"}}))).into_response();
    };
    let v = serde_json::from_slice::<Value>(&b).unwrap_or_default();
    let mut out=app.store.run(move|db|{
 let tx=db.unchecked_transaction()?;let db=&*tx;
 let path=uri.path();
 if path.ends_with("capabilities"){return ok(json!({"version":1,"apiVersion":1,"specVersion":1,"features":["sessions","heartbeat","revoke","view","usage","session-tag","connected-providers"],"sessions":{"tokenPrefix":"olx_","ttlSec":{"default":900,"min":60,"max":3600}},"view":{"strategies":["inject","server-view","both"],"maxIds":5000,"prefix":false,"shapes":["openai","codex"],"connectedProviders":true},"policy":[],"mcp":false,"usage":true}))}
 if path.ends_with("providers"){
 return connected(db)}
 let child=key.starts_with("olx_");
 if m==Method::POST{
 if child{return fail(403,"A launch session token cannot mint another session")}
 let out=mint(db,&v,&p.id,&key)?;if out.status().is_success(){tx.commit()?}return Ok(out)
 }
 let id=&params["id"];
 let missing=||status(404,json!({"error":{"message":"Launch session not found","type":"invalid_request_error","code":"not_found"}}));
 let Some(s)=rows(db,"SELECT * FROM launch_sessions WHERE id=? AND parent_key_id=? AND (?=0 OR secret_hash=?)",params![id,p.id,child,fingerprint(&key)])?.pop() else{return missing()};
 if m==Method::GET{return summary(db,&s)}
 if m==Method::DELETE{
 let at=s["revokedAt"].as_str().map_or_else(now,str::to_owned);
 db.execute("UPDATE launch_sessions SET revoked_at=?,secret_hash=NULL WHERE id=?",params![at,id])?;
 tx.commit()?;return ok(json!({"sessionId":id,"revoked":true,"revokedAt":at}))}
 if !s["revokedAt"].is_null()||s["expiresAt"].as_str().unwrap_or_default()<=now().as_str(){return missing()}
 if !v.as_object().is_some_and(|o|!o.is_empty()&&o.iter().all(|(k,x)|match k.as_str(){"heartbeat"=>x==true,"view"=>valid_view(x),_=>false})){return fail(400,"Invalid request body")}
 let mut exp=s["expiresAt"].clone();let mut seen=s["lastSeenAt"].clone();
 if v["heartbeat"]==true{
 let hard=chrono::DateTime::parse_from_rfc3339(s["createdAt"].as_str().unwrap_or_default())?.timestamp_millis()+86400000;
 let t=chrono::Utc::now().timestamp_millis();seen=json!(iso(t));exp=json!(iso(hard.min(t+s["ttlSeconds"].as_i64().unwrap_or(900)*1000)))}
 let data=v.get("view").map(Value::to_string).or_else(||s["viewJson"].as_str().map(str::to_owned));
 db.execute("UPDATE launch_sessions SET expires_at=?,last_seen_at=?,view_json=? WHERE id=?",params![exp.as_str(),seen.as_str(),data,id])?;
 tx.commit()?;ok(json!({"sessionId":id,"expiresAt":exp,"lastSeenAt":seen,"view":view(&serde_json::from_str(data.as_deref().unwrap_or("null"))?)}))
 }).await.unwrap_or_else(internal);
    out.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    out
}
fn summary(db: &Connection, s: &Value) -> Result<Response> {
    let mut v = json!({"sessionId":s["id"],"toolId":s["toolId"],"sessionTag":s["sessionTag"],"agentSessionId":null,"startedAt":s["createdAt"],"requests":0,"errors":0,"inputTokens":0,"outputTokens":0,"cacheReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"unpricedRequests":0,"models":[],"fallbacks":0});
    if let Some(a)=rows(db,"SELECT id agent_session_id,request_count requests,error_count errors,tokens_input input_tokens,tokens_output output_tokens,tokens_cache_read cache_read_tokens,tokens_cache_creation cache_creation_tokens,tokens_reasoning reasoning_tokens,unpriced_count unpriced_requests,cost_usd FROM agent_sessions WHERE api_key_id=? AND (id=? OR client_session_id=?) ORDER BY last_seen_at DESC LIMIT 1",params![s["parentKeyId"].as_str(),s["agentSessionId"].as_str(),s["sessionTag"].as_str()])?.pop(){
 v.as_object_mut().unwrap().extend(a.as_object().unwrap().clone());
 v["models"]=json!(rows(db,"SELECT DISTINCT model FROM usage_history WHERE agent_session_id=? AND api_key_id=? AND model IS NOT NULL ORDER BY model",params![a["agentSessionId"].as_str(),s["parentKeyId"].as_str()])?.iter().map(|r|&r["model"]).collect::<Vec<_>>());}
    if !s["revokedAt"].is_null() {
        v["endedAt"] = s["revokedAt"].clone()
    }
    ok(v)
}
