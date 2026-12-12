// Native chat response cache. Replays are process-local and never persisted.
// The SQLite cache uses an exact signature, not an embedding similarity search.
use super::*;
use axum::{
    body::{Body, Bytes},
    http::HeaderMap,
};
use futures_util::StreamExt;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Weak,
    time::Instant,
};
use tokio::sync::OwnedMutexGuard;

const LIMIT: usize = 1024 * 1024;
type Settings = BTreeMap<String, Value>;
type Key = [u8; 32];
struct Replay {
    expires: Instant,
    signature: Key,
    data: Bytes,
}
#[derive(Default)]
pub struct Cache {
    gates: Mutex<HashMap<Key, Weak<Mutex<()>>>>,
    replies: Mutex<HashMap<Key, Replay>>,
}
#[derive(Default)]
pub struct RequestCache {
    namespace: Key,
    replay: Option<Key>,
    enabled: bool,
    bypass: bool,
}
fn hash(parts: &[&[u8]]) -> Key {
    let mut h = Sha256::new();
    for part in parts {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part)
    }
    h.finalize().into()
}
pub fn headers(headers: &HeaderMap, policy: Option<&keys::Policy>) -> RequestCache {
    if policy.is_some_and(|p| p.no_log) {
        return RequestCache::default();
    }
    let get = |name: &str| headers.get(name).map_or(&[][..], |v| v.as_bytes());
    let namespace = hash(&[
        b"omniroute-cache-v1",
        policy.map_or(&[][..], |p| p.id.as_bytes()),
        get("authorization"),
        get("x-api-key"),
        get("cookie"),
        get("x-session-id"),
        get("x-omniroute-session-id"),
    ]);
    let replay = ["idempotency-key", "x-request-id"]
        .iter()
        .map(|k| get(k))
        .find(|k| !k.is_empty() && k.len() <= 512)
        .map(|k| hash(&[&namespace, k]));
    RequestCache {
        namespace,
        replay,
        enabled: true,
        bypass: get("x-omniroute-no-cache").eq_ignore_ascii_case(b"true"),
    }
}

pub struct Pending {
    _lock: OwnedMutexGuard<()>,
    signature: Key,
    model: String,
    replay: Option<Key>,
    window: Duration,
    persist: bool,
    ttl: i64,
    capacity: i64,
}
fn number(cfg: &Settings, key: &str, default: u64) -> u64 {
    cfg.get(key)
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .unwrap_or(default)
}
// Internal attribution for an exact replay, without a billable call ID.
#[derive(Clone)]
pub(crate) struct CachedProvider(pub String);
fn hit(data: Bytes, replay: bool, provider: &config::Provider) -> Response {
    let mut res = Response::builder().header("content-type", "application/json");
    res = if replay {
        res.header("x-omniroute-idempotent", "true")
    } else {
        res.header("x-omniroute-cache", "HIT")
    };
    let mut response = res.body(Body::from(data)).unwrap();
    response
        .extensions_mut()
        .insert(CachedProvider(provider.id.clone()));
    response
}
impl RequestCache {
    pub fn relay_session(&self, h: &HeaderMap) -> Option<String> {
        (self.enabled
            && ["x-session-id", "x-omniroute-session-id"]
                .iter()
                .any(|k| h.get(*k).is_some_and(|v| !v.is_empty()))
            && ["authorization", "cookie", "x-api-key"]
                .iter()
                .any(|k| h.contains_key(*k)))
        .then(|| format!("native:{}", hex::encode(self.namespace)))
    }
    pub async fn lookup(
        &self,
        app: &App,
        settings: &Settings,
        provider: &config::Provider,
        endpoint: &str,
        body: &Value,
        payload: &Value,
    ) -> std::result::Result<Option<Pending>, Response> {
        if !self.enabled
            || body["stream"] == true
            || !matches!(endpoint, "chat/completions" | "messages")
        {
            return Ok(None);
        }
        let persist = !self.bypass
            && body["stream"] == false
            && (body["temperature"].is_null() || body["temperature"].as_f64() == Some(0.))
            && settings.get("semanticCacheEnabled") != Some(&Value::Bool(false));
        if !persist && self.replay.is_none() {
            return Ok(None);
        }
        let Some(server) = app.server.as_ref() else {
            return Ok(None);
        };
        let signature = hash(&[
            &self.namespace,
            endpoint.as_bytes(),
            provider
                .connection
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
            provider.id.as_bytes(),
            provider.base.as_bytes(),
            provider.chat_path.as_deref().unwrap_or_default().as_bytes(),
            body.to_string().as_bytes(),
            payload.to_string().as_bytes(),
        ]);
        let signature = match payload["model"]
            .as_str()
            .and_then(|id| provider.compat.get(id))
        {
            Some(options) => hash(&[&signature, options.to_string().as_bytes()]),
            None => signature,
        };
        let gate_key = self.replay.unwrap_or(signature);
        let cache = &server.cache;
        let mutex = {
            let mut gates = cache.gates.lock().await;
            if gates.len() >= 1024 {
                gates.retain(|_, v| v.strong_count() > 0);
            }
            if let Some(lock) = gates.get(&gate_key).and_then(Weak::upgrade) {
                lock
            } else {
                if gates.len() >= 1024 {
                    return Err(error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Too many pending requests",
                    ));
                }
                let lock = Arc::new(Mutex::new(()));
                gates.insert(gate_key, Arc::downgrade(&lock));
                lock
            }
        };
        let guard = mutex.lock_owned().await;
        if let Some(id) = self.replay {
            let mut replies = cache.replies.lock().await;
            replies.retain(|_, v| v.expires > Instant::now());
            if let Some(r) = replies.get(&id) {
                if r.signature != signature {
                    return Err(error(
                        StatusCode::CONFLICT,
                        "Idempotency key already used for another request",
                    ));
                }
                return Err(hit(r.data.clone(), true, provider));
            }
        }
        if persist {
            let secret = app.shared.clone().unwrap();
            match app
                .store
                .run(move |db| lookup_sql(db, &secret, &hex::encode(signature)))
                .await
            {
                Ok(Some(data)) => {
                    if let Some(id) = self.replay {
                        cache
                            .remember(id, signature, data.clone(), window(settings))
                            .await;
                    }
                    return Err(hit(data, false, provider));
                }
                Ok(None) => (),
                Err(e) => eprintln!("Cache lookup failed: {e}"),
            }
        }
        let ttl = env::var("SEMANTIC_CACHE_TTL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
            .unwrap_or_else(|| number(settings, "semanticCacheTTL", 1800000));
        Ok(Some(Pending {
            _lock: guard,
            signature,
            model: payload["model"].as_str().unwrap_or_default().into(),
            replay: self.replay,
            window: window(settings),
            persist,
            ttl: ttl.min(31536000000) as i64,
            capacity: number(settings, "semanticCacheMaxSize", 100).min(10000) as i64,
        }))
    }
}
pub fn window(settings: &Settings) -> Duration {
    Duration::from_millis(number(settings, "idempotencyWindowMs", 5000).min(86400000))
}
impl Cache {
    pub async fn inflight(&self) -> usize {
        self.gates
            .lock()
            .await
            .values()
            .filter(|g| g.strong_count() > 0)
            .count()
    }
    pub async fn active(&self) -> usize {
        let mut replies = self.replies.lock().await;
        replies.retain(|_, v| v.expires > Instant::now());
        replies.len()
    }
    async fn remember(&self, id: Key, signature: Key, data: Bytes, window: Duration) {
        let mut replies = self.replies.lock().await;
        while replies.len() >= 512
            || replies.values().map(|r| r.data.len()).sum::<usize>() + data.len() > 32 * LIMIT
        {
            let Some(oldest) = replies
                .iter()
                .min_by_key(|(_, r)| r.expires)
                .map(|(k, _)| *k)
            else {
                break;
            };
            replies.remove(&oldest);
        }
        replies.insert(
            id,
            Replay {
                expires: Instant::now() + window,
                signature,
                data,
            },
        );
    }
}
fn lookup_sql(db: &Connection, secret: &Secrets, sig: &str) -> Result<Option<Bytes>> {
    let tx = db.unchecked_transaction()?;
    let item=tx.query_row("SELECT response,tokens_saved FROM semantic_cache WHERE signature=? AND julianday(expires_at)>julianday('now')",[sig],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?))).optional()?;
    let result = if let Some((enc, tokens)) = item
        && let Ok(value) = secret.decode(enc)
        && let Some(raw) = value.strip_prefix(sig)
        && raw.starts_with('{')
    {
        tx.execute(
            "UPDATE semantic_cache SET hit_count=hit_count+1 WHERE signature=?",
            [sig],
        )?;
        tx.execute(
            "UPDATE native_cache_stats SET hits=hits+1,saved=saved+?",
            [tokens],
        )?;
        Some(Bytes::copy_from_slice(raw.as_bytes()))
    } else {
        tx.execute("UPDATE native_cache_stats SET misses=misses+1", [])?;
        None
    };
    tx.commit()?;
    Ok(result)
}
impl Pending {
    async fn save(self, app: &App, data: Vec<u8>) {
        let Ok(v) = serde_json::from_slice::<Value>(&data) else {
            return;
        };
        if v.get("error").is_some()
            || (!v["choices"][0]["message"].is_object()
                && !(v["type"] == "message" && v["content"].is_array()))
        {
            return;
        }
        let bytes = Bytes::from(data);
        if let Some(id) = self.replay {
            app.server
                .as_ref()
                .unwrap()
                .cache
                .remember(id, self.signature, bytes.clone(), self.window)
                .await;
        }
        if !self.persist {
            return;
        }
        let usage = &v["usage"];
        let tokens = |a: &str, b: &str| usage[a].as_u64().or(usage[b].as_u64()).unwrap_or(0);
        let saved = tokens("prompt_tokens", "input_tokens")
            .saturating_add(tokens("completion_tokens", "output_tokens"))
            .min(i32::MAX as u64);
        let sec = app.shared.clone().unwrap();
        let sig = hex::encode(self.signature);
        let result=app.store.run(move|db|{
            let now=chrono::Utc::now();
            let expires=now+chrono::Duration::milliseconds(self.ttl);
            let encrypted=sec.encode(&format!("{sig}{}",std::str::from_utf8(&bytes)?.trim_start()))?;
            let tx=db.unchecked_transaction()?;
            tx.execute("DELETE FROM semantic_cache WHERE julianday(expires_at)<=julianday('now')",[])?;
            tx.execute("INSERT OR REPLACE INTO semantic_cache(id,signature,model,prompt_hash,response,tokens_saved,hit_count,created_at,expires_at) VALUES(?,?,?,?,?,?,0,?,?)",params![uuid::Uuid::new_v4().to_string(),sig,self.model,&sig[..16],encrypted,saved,now.to_rfc3339(),expires.to_rfc3339()])?;
            let removed=tx.execute("DELETE FROM semantic_cache WHERE rowid IN (SELECT rowid FROM semantic_cache ORDER BY rowid DESC LIMIT -1 OFFSET ?)",[self.capacity])?;
            if removed>0{tx.execute("UPDATE native_cache_stats SET evictions=evictions+?",[removed])?;}
            tx.commit()?;
            Ok(())
        }).await;
        if let Err(e) = result {
            eprintln!("Cache save failed: {e}")
        }
    }
    pub fn wrap(self, app: App, r: Response) -> Response {
        if r.status() != StatusCode::OK
            || !r
                .headers()
                .get("content-type")
                .is_some_and(|h| h.as_bytes().starts_with(b"application/json"))
            || r.headers().contains_key("content-encoding")
        {
            return r;
        }
        let (parts, body) = r.into_parts();
        let mut stream = body.into_data_stream();
        let out = async_stream::stream! {
            let mut data=Vec::new();
            let mut pending=Some(self);
            while let Some(chunk)=stream.next().await{
                match chunk {
                    Ok(c)=>{
                        if pending.is_some() && data.len()+c.len()<=LIMIT {data.extend_from_slice(&c)}else{pending=None;}
                        yield Ok::<_,axum::Error>(c);
                    }
                    Err(e)=>{yield Err(e);return}
                }
            }
            if let Some(entry)=pending{entry.save(&app,data).await;}
        };
        Response::from_parts(parts, Body::from_stream(out))
    }
}

pub const SCHEMA:&str="CREATE TABLE IF NOT EXISTS native_cache_stats(id INTEGER PRIMARY KEY,hits INTEGER,misses INTEGER,saved INTEGER,evictions INTEGER DEFAULT 0);
    INSERT OR IGNORE INTO native_cache_stats(id,hits,misses,saved) VALUES(1,0,0,0);";
pub fn stats(db: &Connection) -> Result<Value> {
    let (hits,misses,saved,count):(u64,u64,u64,u64)=db.query_row("SELECT hits,misses,saved,(SELECT count(*) FROM semantic_cache WHERE julianday(expires_at)>julianday('now')) FROM native_cache_stats WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    Ok(
        json!({"hits":hits,"misses":misses,"hitRate":100.*hits as f64/(hits+misses).max(1) as f64,"tokensSaved":saved,"entries":count,"size":count,"memoryEntries":0,"dbEntries":count}),
    )
}
pub fn capacity_stats(db: &Connection, stats: &Value) -> Result<Value> {
    let (bytes,evictions):(u64,u64)=db.query_row("SELECT (SELECT coalesce(sum(length(CAST(response AS BLOB))),0) FROM semantic_cache),evictions FROM native_cache_stats WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let capacity = number(
        &dashboard::values(db, "settings")?,
        "semanticCacheMaxSize",
        100,
    )
    .min(10000);
    // Each encrypted entry has a hex payload and a bounded signature/nonce/tag.
    let max_bytes = capacity * (LIMIT as u64 * 2 + 201);
    Ok(
        json!({"size":stats["size"],"maxSize":capacity,"bytes":bytes,"maxBytes":max_bytes,"evictions":evictions,"hits":stats["hits"],"misses":stats["misses"],"hitRate":stats["hitRate"]}),
    )
}
pub fn by_provider(db: &Connection) -> Result<Value> {
    let mut out = json!({});
    for r in native::rows(
        db,
        "SELECT provider,count(*) requests,sum(tokens_input) input_tokens,sum(tokens_cache_read) cached_tokens,sum(tokens_cache_creation) cache_creation_tokens FROM usage_history WHERE (tokens_cache_read>0 OR tokens_cache_creation>0) AND id>coalesce((SELECT CAST(value AS INTEGER) FROM key_value WHERE namespace='metricReset' AND key='prompt'),0) GROUP BY provider",
        [],
    )? {
        if let Some(p) = r["provider"].as_str() {
            let mut row = r.clone();
            row.as_object_mut().unwrap().remove("provider");
            out[p] = row
        }
    }
    Ok(out)
}
pub fn valid_setting(k: &str, v: &Value) -> bool {
    match k {
        "semanticCacheTTL" | "semanticCacheMaxSize" | "idempotencyWindowMs" => {
            v.as_u64().is_some_and(|n| n > 0)
        }
        "promptCacheStrategy" => matches!(v.as_str(), Some("auto" | "system-only" | "manual")),
        "alwaysPreserveClientCache" => matches!(v.as_str(), Some("auto" | "always" | "never")),
        "promptCacheEnabled" | "semanticCacheEnabled" => v.is_boolean(),
        _ => false,
    }
}
pub fn prompt(cfg: &Settings, body: &mut Value, endpoint: &str, provider: &str) {
    if !matches!(endpoint, "messages" | "chat/completions") {
        return;
    }
    let preserve = cfg.get("alwaysPreserveClientCache").and_then(Value::as_str) != Some("never");
    let strategy = cfg
        .get("promptCacheStrategy")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let enabled =
        cfg.get("promptCacheEnabled") != Some(&Value::Bool(false)) && strategy != "manual";
    if endpoint == "chat/completions" {
        if !matches!(
            provider,
            "zai" | "qwen" | "deepseek" | "claude" | "anthropic"
        ) {
            return;
        }
        if !preserve {
            body.as_object_mut().unwrap().remove("prompt_cache_key");
        }
        if !enabled || body.get("prompt_cache_key").is_some() {
            return;
        }
        let prefix = body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .take_while(|m| {
                m["role"] == "system"
                    || (strategy == "auto"
                        && matches!(m["role"].as_str(), Some("assistant" | "tool")))
            })
            .map(|m| {
                m["content"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| m["content"].to_string())
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !prefix.is_empty() {
            body["prompt_cache_key"] =
                format!("omni-{}", &hex::encode(Sha256::digest(prefix))[..32]).into();
        }
        return;
    }
    let mut exists = body.get("cache_control").is_some();
    if !preserve {
        body.as_object_mut().unwrap().remove("cache_control");
    }
    let mut inspect = |v: &mut Value| {
        if let Some(obj) = v.as_object_mut() {
            exists |= obj.contains_key("cache_control");
            if !preserve {
                obj.remove("cache_control");
            }
        }
    };
    for k in ["system", "tools"] {
        if let Some(items) = body.get_mut(k).and_then(Value::as_array_mut) {
            items.iter_mut().for_each(&mut inspect);
        }
    }
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages {
            if let Some(items) = msg.get_mut("content").and_then(Value::as_array_mut) {
                items.iter_mut().for_each(&mut inspect);
            }
        }
    }
    if !enabled || (exists && preserve) {
        return;
    }
    if let Some(text) = body["system"].as_str().filter(|s| !s.is_empty()) {
        body["system"] = json!([{"type":"text","text":text}]);
    }
    if let Some(block) = body
        .get_mut("system")
        .and_then(Value::as_array_mut)
        .and_then(|a| a.last_mut())
        .filter(|b| b.is_object())
    {
        block["cache_control"] = json!({"type":"ephemeral"});
    }
    if strategy == "auto"
        && let Some(tool) = body
            .get_mut("tools")
            .and_then(Value::as_array_mut)
            .and_then(|a| a.last_mut())
            .filter(|b| b.is_object())
    {
        tool["cache_control"] = json!({"type":"ephemeral"});
    }
}
pub fn cleanup(db: &Connection) -> Result<()> {
    db.execute(
        "DELETE FROM semantic_cache WHERE julianday(expires_at)<=julianday('now')",
        [],
    )?;
    db.execute("DELETE FROM native_oauth WHERE expires<=unixepoch()", [])?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prompt_policy() {
        let mut cfg = Settings::new();
        let mut request = json!({"messages":[{"role":"system","content":"rules"},{"role":"user","content":"test"}]});
        prompt(
            &cfg,
            &mut request,
            "chat/completions",
            "openai-compatible-test",
        );
        assert!(request.get("prompt_cache_key").is_none());
        prompt(&cfg, &mut request, "chat/completions", "qwen");
        assert_eq!(
            request["prompt_cache_key"],
            format!("omni-{}", &hex::encode(Sha256::digest("rules"))[..32])
        );
        let base = json!({"system":"rules","tools":[{"name":"sample"}]});
        let mut req = base.clone();
        prompt(&cfg, &mut req, "messages", "claude");
        assert_eq!(req["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(req["tools"][0]["cache_control"]["type"], "ephemeral");
        cfg.insert("promptCacheStrategy".into(), json!("system-only"));
        let mut req = base.clone();
        prompt(&cfg, &mut req, "messages", "claude");
        assert!(req["tools"][0].get("cache_control").is_none());
        cfg.insert("promptCacheStrategy".into(), json!("manual"));
        let mut req = base.clone();
        prompt(&cfg, &mut req, "messages", "claude");
        assert_eq!(req, base);
        req["tools"][0]["cache_control"] = json!({"type":"ephemeral","ttl":"1h"});
        prompt(&cfg, &mut req, "messages", "claude");
        assert_eq!(req["tools"][0]["cache_control"]["ttl"], "1h");
        cfg.insert("alwaysPreserveClientCache".into(), json!("never"));
        prompt(&cfg, &mut req, "messages", "claude");
        assert_eq!(req, base);
    }
}
