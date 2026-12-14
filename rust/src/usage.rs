pub(crate) mod cache_write;
pub(crate) mod context;
pub(crate) mod tool_latency;
use crate::db::Store;
use axum::{body::Body, response::Response};
use futures_util::StreamExt;
use rusqlite::params;
use serde_json::{Value, json};
use std::time::Instant;

pub struct Details {
    client: Option<String>,
    translated: Option<String>,
    passthrough: bool,
    response: Option<String>,
}
impl Details {
    pub fn new(client: &Value, translated: &Value, passthrough: bool) -> Self {
        let limited = |v: &Value| Some(v.to_string()).filter(|s| s.len() <= 1024 * 1024);
        Self {
            client: limited(client),
            translated: limited(translated),
            passthrough,
            response: None,
        }
    }
}
pub struct Attempt {
    pub(crate) combo: Option<crate::combo_trace::CallTarget>,
    pub(crate) _ticket: Option<crate::pace::admission::Ticket>,
    pub run_hash: Option<String>,
    pub conversation: Option<std::sync::Arc<crate::conversations::Tracked>>,
    pub context_counts: Option<String>,
    pub context_tag: Option<String>,
    pub billing_team: Option<String>,
    pub details: Option<Details>,
    pub attempt: usize,
    pub call_id: String,
    pub native: bool,
    pub source: String,
    pub target: String,
    pub private: bool,
    pub path: String,
    pub requested: String,
    pub alias: String,
    pub key: Option<(String, String)>,
    pub connection: String,
    pub provider: String,
    pub model: String,
    pub start: Instant,
}
#[derive(Default)]
struct Tokens {
    tool: tool_latency::Timing,
    reasoning: Option<u64>,
    cache_read: Option<u64>,
    cache_write: cache_write::Receipt,
    input: u64,
    output: u64,
}
impl Tokens {
    fn parse(&mut self, bytes: &[u8], time: Option<u64>) {
        let Ok(data) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        if let Some(ms) = time {
            self.tool.observe(&data, ms);
        }
        for usage in [
            &data["usage"],
            &data["message"]["usage"],
            &data["response"]["usage"],
        ] {
            if let Some(n) = usage["input_tokens"]
                .as_u64()
                .or(usage["prompt_tokens"].as_u64())
            {
                self.input = n;
            }
            if let Some(n) = usage["cache_read_input_tokens"]
                .as_u64()
                .or_else(|| usage["prompt_tokens_details"]["cached_tokens"].as_u64())
                .or_else(|| usage["input_tokens_details"]["cached_tokens"].as_u64())
            {
                self.cache_read = Some(n);
            }
            self.cache_write.observe(usage);
            if let Some(n) = usage["completion_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .or_else(|| usage["output_tokens_details"]["reasoning_tokens"].as_u64())
                .or_else(|| usage["reasoning_tokens"].as_u64())
            {
                self.reasoning = Some(n);
            }
            if let Some(n) = usage["output_tokens"]
                .as_u64()
                .or(usage["completion_tokens"].as_u64())
            {
                self.output = n;
            }
        }
    }
}
impl Attempt {
    pub async fn retried(self, store: Store, status: u16) {
        let first = self.start.elapsed().as_millis() as u64;
        self.save(store, status, first, Tokens::default()).await
    }
    async fn save(self, store: Store, status: u16, first: u64, tokens: Tokens) {
        let elapsed = self.start.elapsed().as_millis() as u64;
        let op = move |db: &rusqlite::Connection| -> anyhow::Result<()> {
            if self.native && !self.private {
                let _ = tokens.tool.record(db, &self.provider);
            }
            let (id, name) = self.key.unzip();
            let mut db = db.unchecked_transaction()?;
            let crate::billing::Charge {
                amount: price,
                rates,
            } = if self.native {
                crate::billing::charge(
                    &db,
                    id.as_deref()
                        .filter(|_| !crate::billing::flat_rate(&self.provider)),
                    &self.alias,
                    &self.model,
                    tokens.input,
                    tokens.output,
                )?
            } else {
                Default::default()
            };
            if self.native
                && (200..300).contains(&status)
                && let Some(key) = id.as_deref()
            {
                let separate_reasoning = tokens
                    .reasoning
                    .filter(|n| *n > tokens.output)
                    .unwrap_or_default();
                let billable = tokens
                    .input
                    .saturating_add(tokens.output)
                    .saturating_add(separate_reasoning);
                crate::quota::tokens::record(
                    &db,
                    key,
                    &self.provider,
                    &self.model,
                    billable,
                    self.private.then_some((tokens.input, tokens.output)),
                )?;
                crate::quota::key::record(
                    &db,
                    key,
                    billable,
                    self.private,
                    if crate::billing::flat_rate(&self.provider) {
                        Some(0.)
                    } else {
                        rates.map(|_| price)
                    },
                )?;
                crate::quota::record(
                    &db,
                    key,
                    &self.connection,
                    &self.provider,
                    &self.model,
                    tokens.input.saturating_add(tokens.output),
                    price,
                )?;
            }
            if self.native
                && !self.private
                && (200..300).contains(&status)
                && matches!(
                    self.path.as_str(),
                    "/v1/chat/completions" | "/v1/responses" | "/v1/messages"
                )
                && let Some(key) = id.as_deref()
                && let Err(e) =
                    crate::gamification::request(&mut db, key, &self.model, &self.provider)
            {
                eprintln!("Unable to record gamification event: {e}");
            }
            let team_cost = if self.billing_team.is_some() {
                crate::billing::estimate(
                    &db,
                    &self.alias,
                    &self.model,
                    tokens.input,
                    tokens.output,
                )?
            } else {
                None
            };
            if self.private {
                if let Some(team) = &self.billing_team
                    && (200..300).contains(&status)
                {
                    db.execute("INSERT INTO native_private_team_spend(team_id,timestamp,cost_usd) VALUES(?,strftime('%Y-%m-%dT%H:%M:%fZ','now'),?)",params![team,team_cost])?;
                }
                db.commit()?;
                return Ok(());
            }
            db.prepare_cached("INSERT INTO usage_history(api_key_id,api_key_name,provider,model,connection_id,tokens_input,tokens_output,tokens_cache_read,tokens_cache_creation,tokens_reasoning,status,success,latency_ms,ttft_ms,timestamp)
                VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now'))")?.execute(params![id,name,self.provider,self.model,self.connection,tokens.input,tokens.output,tokens.cache_read.unwrap_or_default(),tokens.cache_write.total.unwrap_or_default(),tokens.reasoning,status.to_string(),(200..300).contains(&status),elapsed,first])?;
            if self.native {
                if let Some(team) = &self.billing_team {
                    db.execute("UPDATE usage_history SET billing_team_id=?,calculated_cost_usd=? WHERE id=last_insert_rowid()",params![team,team_cost])?;
                }
                db.prepare_cached("INSERT INTO native_cost VALUES(?,?)")?
                    .execute(params![db.last_insert_rowid(), price])?;
                if (200..300).contains(&status) && !self.requested.contains('/') {
                    db.execute("INSERT OR REPLACE INTO key_value(namespace,key,value) SELECT 'lkgp',name||':'||coalesce(nullif(id,''),name),json_quote(?2) FROM combos WHERE name=?1",params![self.requested,self.provider])?;
                }
                let call = self.call_id;
                let combo = self.combo.as_ref();
                db.prepare_cached("INSERT INTO call_logs(
                       id,timestamp,method,source_format,target_format,path,status,model,provider,connection_id,
                       duration,tokens_in,tokens_out,tokens_cache_read,tokens_cache_creation,tokens_reasoning,
                       has_pipeline_details,api_key_id,api_key_name,requested_model,combo_name,combo_step_id,
                       combo_execution_key,account,session_tag,context_token_counts,correlation_id,native_run_hash,
                       tokens_cache_creation_5m,tokens_cache_creation_1h,cache_creation_tier_status,native_context_tag
                     ) VALUES(
                       ?1,strftime('%Y-%m-%dT%H:%M:%fZ','now'),'POST',?2,?3,?4,?5,?6,?7,?8,
                       ?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,
                       coalesce(?19,(SELECT name FROM combos WHERE name=?18)),?20,?21,
                       (SELECT name FROM provider_connections WHERE id=?8),?22,?23,?28,?24,?25,?26,?27,?29
                     )")?.execute(params![
                        call,self.source,self.target,self.path,status,self.model,self.provider,self.connection,
                        elapsed,tokens.input,tokens.output,tokens.cache_read,tokens.cache_write.total,tokens.reasoning,
                        self.details.is_some(),id,name,self.requested,combo.map(|c|&c.name),
                        combo.map(|c|&c.step_id),combo.map(|c|&c.execution_key),self.conversation.as_ref().map(|t|&t.id),self.context_counts,
                        if self.conversation.is_some(){self.run_hash}else{None},tokens.cache_write.short,
                        tokens.cache_write.long,tokens.cache_write.status(),
                        self.conversation.as_ref().map_or(&call,|t|&t.call),
                        self.conversation.as_ref().and(self.context_tag.as_ref())
                    ]
                )?;
                if id.is_some()
                    && !crate::billing::flat_rate(&self.provider)
                    && let Some(rates) = rates
                {
                    db.execute("INSERT INTO request_cost_ledger(api_key_id,provider,model,tokens_input,tokens_output,
                        tokens_cache_read,tokens_cache_creation,tokens_reasoning,unit_price_input,unit_price_output,
                        amount_usd,success,timestamp,request_id)
                        SELECT api_key_id,provider,model,coalesce(tokens_in,0),coalesce(tokens_out,0),
                        coalesce(tokens_cache_read,0),coalesce(tokens_cache_creation,0),coalesce(tokens_reasoning,0),
                        ?,?,?,?,timestamp,correlation_id FROM call_logs WHERE id=?",
                        params![rates.0,rates.1,price,(200..300).contains(&status),call])?;
                }
                db.prepare_cached(
                    "INSERT INTO native_route_events(call_id,cost,attempt) VALUES(?,?,?)",
                )?
                .execute(params![call, price, self.attempt])?;
                if let Some(d) = self.details {
                    db.execute("INSERT INTO request_detail_logs(id,call_log_id,timestamp,client_request,translated_request,provider_response,client_response,provider,model,source_format,target_format,duration_ms) VALUES(?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now'),?,?,?,?,?,?,?,?,?)",params![uuid::Uuid::new_v4().to_string(),call,d.client,d.translated,if d.passthrough{d.response.as_ref()}else{None},d.response,self.provider,self.model,self.source,self.target,elapsed])?;
                    db.execute("DELETE FROM request_detail_logs WHERE rowid IN (SELECT rowid FROM request_detail_logs ORDER BY rowid DESC LIMIT -1 OFFSET 200)",[])?;
                }
            }
            db.commit()?;
            Ok(())
        };
        let result = store.run(op).await;
        if let Err(e) = result {
            eprintln!("Usage history failed: {e}")
        }
    }
    pub fn observe(mut self, store: Store, response: Response) -> Response {
        let (parts, body) = response.into_parts();
        let kind = parts
            .headers
            .get("content-type")
            .and_then(|s| s.to_str().ok())
            .unwrap_or_default();
        let sse = kind.starts_with("text/event-stream");
        let json = kind.starts_with("application/json");
        let status = parts.status.as_u16();
        let mut input = body.into_data_stream();
        let first = self.start.elapsed().as_millis() as u64;
        let stream = async_stream::stream! {
            let mut buf=vec![];
            let mut capture=self.details.as_ref().filter(|_|json||sse).map(|_|Vec::new());
            let mut tokens=Tokens::default();
            const LIMIT:usize=1024*1024;
            while let Some(chunk)=input.next().await{
                let chunk=match chunk{
                    Ok(b)=>b,
                    Err(e)=>{self.save(store,502,first,tokens).await;yield Err(e);return}
                };
                if let Some(bytes)=&mut capture{
                    if bytes.len()+chunk.len()<=LIMIT{bytes.extend_from_slice(&chunk)}else{capture=None}
                }
                if sse{
                    for line in chunk.split_inclusive(|c|*c==b'\n'){
                        if buf.len()+line.len()<=LIMIT{buf.extend_from_slice(line)}
                        if line.last()==Some(&b'\n'){
                            if let Some(bytes)=buf.strip_prefix(b"data:"){tokens.parse(bytes,Some(self.start.elapsed().as_millis() as u64))}
                            buf.clear();
                        }
                    }
                }else if json && buf.len()+chunk.len()<=LIMIT{buf.extend_from_slice(&chunk)}
                yield Ok(chunk);
            }
            if json{tokens.parse(&buf,None)}
            if let Some(d)=&mut self.details{d.response=capture.and_then(|b|String::from_utf8(b).ok());}
            self.save(store,status,first,tokens).await;
        };
        Response::from_parts(parts, Body::from_stream(stream))
    }
}

// Apply the client's context allowance only after accounting and caching raw
// provider usage. Never add this allowance to the persisted or billed counts.
pub fn allowance(settings: &std::collections::BTreeMap<String, Value>) -> u64 {
    std::env::var("USAGE_TOKEN_BUFFER")
        .ok()
        .and_then(|s| s.parse().ok())
        .or_else(|| settings.get("usageTokenBuffer").and_then(Value::as_u64))
        .unwrap_or(2000)
}
fn evidence(u: &Value) -> Value {
    let source = |known: bool, estimated: bool| {
        if !known {
            json!({"source":"unknown"})
        } else if estimated {
            json!({"source":"estimated","method":"legacy_estimate"})
        } else {
            json!({"source":"reported"})
        }
    };
    let present = |paths: &[&str]| {
        paths
            .iter()
            .any(|p| u.pointer(p).and_then(Value::as_u64).is_some())
    };
    let mut creation = cache_write::Receipt::default();
    creation.observe(u);
    let estimated = u["estimated"] == true;
    json!({
        "input":source(present(&["/prompt_tokens","/input_tokens","/input","/promptTokenCount"]),estimated),
        "output":source(present(&["/completion_tokens","/output_tokens","/output","/candidatesTokenCount"]),estimated),
        "cacheRead":source(u["cache_evidence"]!="invalid" && present(&["/cacheRead","/cache_read_input_tokens","/cached_tokens","/prompt_cache_hit_tokens","/cachedContentTokenCount","/prompt_tokens_details/cached_tokens","/input_tokens_details/cached_tokens"]),false),
        "cacheCreation":source(creation.total.is_some()||present(&["/cacheCreation","/cache_created_input_tokens","/cache_write_tokens"]),false)
    })
}
fn adjust(value: &mut Value, buffer: u64) -> bool {
    let mut changed = false;
    for path in ["/usage", "/message/usage", "/response/usage"] {
        let Some(node) = value.pointer_mut(path).filter(|u| u.is_object()) else {
            continue;
        };
        if node.get("usage_evidence").is_none() {
            node["usage_evidence"] = evidence(node);
            changed = true;
        }
        let buffer = if node["estimated"] == true { 0 } else { buffer };
        let usage = node.as_object_mut().unwrap();
        for key in ["prompt_tokens", "input_tokens", "total_tokens"] {
            if let Some(n) = usage.get(key).and_then(Value::as_u64) {
                usage.insert(key.into(), n.saturating_add(buffer).into());
                changed = true;
            }
        }
        if !usage.contains_key("total_tokens")
            && let (Some(p), Some(c)) = (
                usage.get("prompt_tokens").and_then(Value::as_u64),
                usage.get("completion_tokens").and_then(Value::as_u64),
            )
        {
            usage.insert("total_tokens".into(), p.saturating_add(c).into());
        }
    }
    changed
}
fn adjusted(
    raw: Vec<u8>,
    sse: bool,
    buffer: Option<u64>,
    tags: Option<&crate::signatures::Context>,
) -> axum::body::Bytes {
    let data = if sse {
        raw.strip_prefix(b"data:")
    } else {
        Some(raw.as_slice())
    };
    if let Some(bytes) = data
        && let Ok(mut v) = serde_json::from_slice::<Value>(bytes)
    {
        if let Some(t) = tags {
            t.observe(&v);
        }
        if !buffer.is_some_and(|n| adjust(&mut v, n)) {
            return raw.into();
        }
        return if sse {
            format!("data: {v}\n").into()
        } else {
            v.to_string().into()
        };
    }
    raw.into()
}
pub fn client_response(
    response: Response,
    buffer: Option<u64>,
    tags: Option<crate::signatures::Context>,
) -> Response {
    if (buffer.is_none() && tags.is_none())
        || !response.status().is_success()
        || response.headers().contains_key("content-encoding")
    {
        return response;
    }
    let content = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let sse = content.starts_with("text/event-stream");
    if !sse && !content.starts_with("application/json") {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    parts.headers.remove("content-length");
    let mut chunks = body.into_data_stream();
    let output = async_stream::stream! {
        let mut buf=Vec::new();
        let mut passthrough=false;
        while let Some(chunk)=chunks.next().await{
            let chunk=match chunk{Ok(c)=>c,Err(e)=>{yield Err(e);return}};
            if !sse && passthrough {yield Ok(chunk);continue}
            for line in chunk.split_inclusive(|b|sse&&*b==b'\n'){
                if buf.len()+line.len()>4*1024*1024{
                    passthrough=true;
                    if !buf.is_empty(){yield Ok(std::mem::take(&mut buf).into());}
                }
                if passthrough{yield Ok(axum::body::Bytes::copy_from_slice(line));}
                else{buf.extend_from_slice(line);}
                if sse && line.last()==Some(&b'\n'){
                    if !passthrough{yield Ok(adjusted(std::mem::take(&mut buf),true,buffer,tags.as_ref()));}
                    passthrough=false;
                }
            }
        }
        if !buf.is_empty(){yield Ok(adjusted(buf,sse,buffer,tags.as_ref()));}
    };
    Response::from_parts(parts, Body::from_stream(output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Bytes, to_bytes};
    #[tokio::test]
    async fn fragmented_sse_buffer() {
        let raw=b"data: {\"message\":{\"usage\":{\"input_tokens\":10}}}\n\ndata: {\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
        for n in [None, Some(0), Some(2000)] {
            let source = futures_util::stream::iter(
                raw.chunks(1)
                    .map(|p| Ok::<_, std::io::Error>(Bytes::copy_from_slice(p))),
            );
            let res = Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(source))
                .unwrap();
            let out = to_bytes(client_response(res, n, None).into_body(), 8192)
                .await
                .unwrap();
            if n.is_none() {
                assert_eq!(out.as_ref(), raw);
                continue;
            }
            let text = std::str::from_utf8(&out).unwrap();
            let n = n.unwrap();
            assert!(text.contains(&format!("\"input_tokens\":{}", n + 10)));
            assert!(text.contains(&format!("\"total_tokens\":{}", n + 6)));
            assert!(text.contains("usage_evidence"));
            assert!(text.ends_with("data: [DONE]\n\n"));
        }
    }
}
