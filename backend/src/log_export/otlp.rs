use super::*;
use anyhow::{Context, bail};
use axum::http::{HeaderName, HeaderValue};
use sha2::{Digest, Sha256};
use std::time::Duration;

const MAX_BYTES: usize = 4 * 1024 * 1024;
pub(super) struct Collector {
    client: reqwest::Client,
    cfg: Value,
    headers: HeaderMap,
}
fn acknowledged(bytes: &[u8], count: usize) -> Result<()> {
    let invalid = "OTLP/HTTP invalid acknowledgement";
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    let value: Value = serde_json::from_slice(bytes).ok().context(invalid)?;
    ensure!(value.is_object(), invalid);
    if let Some(part) = value.get("partialSuccess") {
        ensure!(part.is_object(), invalid);
        if let Some(v) = part.get("rejectedSpans") {
            let zero = if let Some(s) = v.as_str() {
                ensure!(
                    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
                    invalid
                );
                s.bytes().all(|b| b == b'0')
            } else {
                v.as_u64().context(invalid)? == 0
            };
            ensure!(
                zero,
                "OTLP/HTTP collector reported partial success ({count} spans not acknowledged)"
            );
        }
    }
    Ok(())
}

fn attribute(attrs: &mut Vec<Value>, key: &str, v: &Value) {
    let value = match v {
        Value::Null => return,
        Value::Bool(_) => json!({"boolValue":v}),
        Value::Number(n) if n.is_f64() && n.as_f64().unwrap().fract() != 0.0 => {
            json!({"doubleValue":v})
        }
        Value::Number(n) => json!({"intValue":n.to_string().trim_end_matches(".0")}),
        Value::String(_) => json!({"stringValue":v}),
        _ => json!({"stringValue":v.to_string()}),
    };
    attrs.push(json!({"key":key,"value":value}));
}

fn request_headers(attrs: &mut Vec<Value>, snapshot: &Value, allowed: &Value) {
    let Some(patterns) = allowed.as_array().filter(|a| !a.is_empty()) else {
        return;
    };
    let Some(data) = snapshot
        .as_str()
        .filter(|s| s.len() <= 1024 * 1024)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return;
    };
    let Some(headers) = data["headers"].as_object().filter(|m| m.len() <= 256) else {
        return;
    };
    let mut selected = BTreeMap::<String, Vec<&Value>>::new();
    for (raw, v) in headers {
        let name = raw.to_ascii_lowercase();
        if raw.len() > 256
            || raw.contains('*')
            || HeaderName::from_bytes(raw.as_bytes()).is_err()
            || source::sensitive(&name)
            || matches!(name.as_str(), "__proto__" | "constructor" | "prototype")
            || !patterns.iter().filter_map(Value::as_str).any(|p| {
                p.strip_suffix('*')
                    .map_or(name == p, |s| name.starts_with(s))
            })
        {
            continue;
        }
        let list = selected.entry(name).or_default();
        match v.as_array() {
            Some(arr) if !arr.is_empty() => list.extend(arr),
            _ => list.push(v),
        }
    }
    let mut bytes = 0;
    let mut count = 0;
    for (name, list) in selected {
        if count >= 32 {
            break;
        }
        if list.len() > 16
            || list.iter().any(|item| {
                item.as_str().is_none_or(|s| {
                    s.len() > 4096
                        || s.chars().any(|c| c.is_control() && c != '\t')
                        || s.to_lowercase().contains("[redacted")
                        || s.to_lowercase().contains("[truncated]")
                        || source::scrub(s) != s
                })
            })
        {
            continue;
        }
        let size = name.len()
            + list
                .iter()
                .map(|v| v.as_str().unwrap().len())
                .sum::<usize>();
        if bytes + size > 16384 {
            continue;
        }
        bytes += size;
        count += 1;
        let values = list
            .iter()
            .map(|v| json!({"stringValue":v}))
            .collect::<Vec<_>>();
        attrs.push(json!({"key":format!("http.request.header.{name}"),"value":{"arrayValue":{"values":values}}}));
        if name == "user-agent" && list.len() == 1 {
            attribute(attrs, "user_agent.original", list[0]);
        }
    }
}
fn usage(r: &Value) -> String {
    let mut values = Vec::new();
    let total = r["tokens_in"]
        .as_i64()
        .zip(r["tokens_out"].as_i64())
        .map(|(i, o)| i.saturating_add(o));
    for (name, v) in [
        ("input", &r["tokens_in"]),
        ("output", &r["tokens_out"]),
        ("total", &json!(total)),
        ("cache_read_input_tokens", &r["tokens_cache_read"]),
        ("cache_creation_input_tokens", &r["tokens_cache_write"]),
    ] {
        if v.is_number() {
            values.push(format!("\"{name}\":{v}"))
        }
    }
    format!("{{{}}}", values.join(","))
}

impl Collector {
    pub(super) fn new(cfg: Value) -> Result<Self> {
        let raw = cfg["headers"].as_str().unwrap_or_default();
        let map: BTreeMap<String, String> = if raw.trim_start().starts_with('{') {
            serde_json::from_str(raw)?
        } else {
            raw.lines()
                .filter_map(|s| s.split_once(':'))
                .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
                .collect()
        };
        let mut headers = HeaderMap::new();
        for (k, v) in map {
            headers.insert(
                HeaderName::from_bytes(k.as_bytes())?,
                HeaderValue::from_str(&v)?,
            );
        }
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.remove("x-langfuse-ingestion-version");
        if cfg["langfuseMapping"] == true {
            headers.insert(
                "x-langfuse-ingestion-version",
                HeaderValue::from_static("4"),
            );
        }
        Ok(Self {
            client: runner::client(cfg["timeoutMs"].as_u64().unwrap_or(30000))?,
            cfg,
            headers,
        })
    }
    async fn post(&self, data: Vec<u8>, count: usize) -> Result<u16> {
        let endpoint = self.cfg["endpoint"].as_str().context("Missing endpoint")?;
        for attempt in 1..=3 {
            let mut delay = 250u64 << (attempt - 1);
            match self
                .client
                .post(endpoint)
                .headers(self.headers.clone())
                .body(data.clone())
                .send()
                .await
            {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    if resp.status().is_success() {
                        let bytes = runner::bounded(resp, 65536).await.map_err(|e| {
                            if e.to_string().contains("size limit") {
                                anyhow::anyhow!(
                                    "OTLP/HTTP acknowledgement exceeds the response size limit"
                                )
                            } else {
                                anyhow::anyhow!("OTLP/HTTP network request failed")
                            }
                        })?;
                        acknowledged(&bytes, count)?;
                        return Ok(code);
                    }
                    let retry = matches!(code, 408 | 429 | 500..);
                    if !retry || attempt == 3 {
                        let reason = if retry { "retryable" } else { "permanent" };
                        let times = if attempt == 1 { "attempt" } else { "attempts" };
                        bail!(
                            "OTLP/HTTP {reason} status {code} ({attempt} {times}, {count} spans not acknowledged)"
                        )
                    }
                    if let Some(v) = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                    {
                        let ms = v
                            .parse::<f64>()
                            .ok()
                            .filter(|s| s.is_finite())
                            .map(|s| (s * 1000.) as u64)
                            .or_else(|| {
                                chrono::DateTime::parse_from_rfc2822(v).ok().map(|t| {
                                    (t.timestamp_millis() - Utc::now().timestamp_millis()).max(0)
                                        as u64
                                })
                            });
                        delay = delay.max(ms.unwrap_or_default()).min(5000);
                    }
                }
                Err(e) if attempt == 3 => {
                    if e.is_timeout() {
                        bail!("OTLP/HTTP request timed out")
                    } else {
                        bail!("OTLP/HTTP network request failed")
                    }
                }
                Err(_) => (),
            }
            tokio::time::sleep(Duration::from_millis(delay)).await
        }
        bail!("OTLP/HTTP retry limit reached")
    }
    pub(super) async fn probe(&self) -> Result<Value> {
        let status = self.post(br#"{"resourceSpans":[]}"#.to_vec(), 0).await?;
        Ok(json!({"ok":true,"detail":format!("OTLP/HTTP status {status}")}))
    }
    fn span(&self, r: &Value) -> Result<Value> {
        let stamp = r["timestamp"].as_str().unwrap_or_default();
        let end = chrono::DateTime::parse_from_rfc3339(stamp)
            .or_else(|_| chrono::DateTime::parse_from_rfc3339(&format!("{stamp}Z")))
            .context("OTLP call-log timestamp is missing or invalid")?
            .timestamp_millis();
        let duration = r["duration_ms"].as_f64().unwrap_or_default().max(0.);
        let end_ns = end as i128 * 1000000;
        let start_ns = end_ns.saturating_sub((duration * 1000000.).round() as i128);
        let error = r["status"].as_i64().unwrap_or_default() >= 400;
        let mut status = json!({"code":if error{2}else{1}});
        let mut message = Value::Null;
        if let Some(text) = r["error_summary"].as_str().filter(|s| !s.is_empty()) {
            let mut safe = text.to_owned();
            for h in self.headers.values().filter_map(|v| v.to_str().ok()) {
                for secret in h.split_whitespace().filter(|s| !s.is_empty()) {
                    safe = safe.replace(secret, "[REDACTED]");
                }
            }
            message = json!(safe);
            if error {
                status["message"] = message.clone()
            }
        }
        let mut a = vec![];
        attribute(&mut a, "gen_ai.operation.name", &json!("chat"));
        for (key, field) in [
            ("gen_ai.provider.name", "provider"),
            ("gen_ai.request.model", "requested_model"),
            ("gen_ai.response.model", "model"),
            ("gen_ai.usage.input_tokens", "tokens_in"),
            ("gen_ai.usage.output_tokens", "tokens_out"),
            ("gen_ai.usage.cache_read.input_tokens", "tokens_cache_read"),
            ("omniroute.usage.evidence", "usage_evidence"),
            ("omniroute.usage.estimated", "usage_estimated"),
            (
                "gen_ai.usage.cache_creation.input_tokens",
                "tokens_cache_write",
            ),
            ("gen_ai.usage.reasoning.output_tokens", "tokens_reasoning"),
            ("http.response.status_code", "status"),
            ("omniroute.combo.name", "combo_name"),
            ("omniroute.combo.step_id", "combo_step_id"),
            ("omniroute.combo.execution_key", "combo_execution_key"),
            ("omniroute.cache_source", "cache_source"),
            ("omniroute.session_tag", "session_tag"),
            ("omniroute.correlation_id", "correlation_id"),
            ("omniroute.ttft_ms", "ttft_ms"),
        ] {
            attribute(&mut a, key, &r[field]);
        }
        request_headers(
            &mut a,
            &r["pipeline_client_request"],
            &self.cfg["requestHeaderAllowlist"],
        );
        let lang = self.cfg["langfuseMapping"] == true;
        if !lang {
            attribute(&mut a, "gen_ai.input.messages", &r["request_body"]);
            attribute(&mut a, "gen_ai.output.messages", &r["response_body"]);
        }
        if r["bodies_truncated"] == true {
            attribute(&mut a, "omniroute.bodies_truncated", &json!(true));
        }
        if lang {
            attribute(&mut a, "langfuse.observation.type", &json!("generation"));
            attribute(&mut a, "langfuse.observation.model.name", &r["model"]);
            attribute(
                &mut a,
                "langfuse.observation.usage_details",
                &json!(usage(r)),
            );
            attribute(&mut a, "langfuse.observation.input", &r["request_body"]);
            attribute(&mut a, "langfuse.observation.output", &r["response_body"]);
            attribute(
                &mut a,
                "langfuse.observation.level",
                &json!(if error { "ERROR" } else { "DEFAULT" }),
            );
            attribute(&mut a, "langfuse.observation.status_message", &message);
            if let Some(ttft) = r["ttft_ms"].as_f64().filter(|v| *v >= 0. && *v <= duration)
                && let Some(t) =
                    chrono::DateTime::from_timestamp_millis((end as f64 - duration + ttft) as i64)
            {
                attribute(
                    &mut a,
                    "langfuse.observation.completion_start_time",
                    &json!(t.to_rfc3339_opts(SecondsFormat::Millis, true)),
                );
            }
            attribute(&mut a, "langfuse.session.id", &r["session_tag"]);
            if self.cfg["identity"] == "keyName" {
                attribute(&mut a, "langfuse.user.id", &r["api_key_name"]);
            }
            if self.cfg["identity"] == "pseudonymous"
                && let Some(id) = r["api_key_id"].as_str().filter(|s| !s.is_empty())
            {
                use hmac::{Hmac, Mac};
                let salt =
                    hex::decode(self.cfg["identitySalt"].as_str().context(
                        "OTLP pseudonymous identity requires a stored destination salt",
                    )?)?;
                let mut mac = Hmac::<Sha256>::new_from_slice(&salt)?;
                mac.update(id.as_bytes());
                attribute(
                    &mut a,
                    "langfuse.user.id",
                    &json!(hex::encode(mac.finalize().into_bytes())),
                );
            }
            attribute(&mut a, "langfuse.trace.name", &r["path"]);
            if self.cfg["environment"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            {
                attribute(&mut a, "langfuse.environment", &self.cfg["environment"]);
            }
            for (key, field) in [
                ("provider", "provider"),
                ("requested_model", "requested_model"),
                ("path", "path"),
                ("combo", "combo_name"),
                ("cache_source", "cache_source"),
                ("status", "status"),
            ] {
                attribute(
                    &mut a,
                    &format!("langfuse.observation.metadata.{key}"),
                    &r[field],
                );
            }
        }
        let id = r["id"].as_str().unwrap_or_default();
        let hash = |kind: &str| hex::encode(Sha256::digest(format!("omniroute.{kind}\0{id}")));
        Ok(
            json!({"traceId":&hash("trace")[..32],"spanId":&hash("span")[..16],"name":r["path"],"kind":3,"startTimeUnixNano":start_ns.to_string(),"endTimeUnixNano":end_ns.to_string(),"attributes":a,"status":status}),
        )
    }
    pub(super) async fn send(&self, records: &[Value]) -> Result<()> {
        let paths = self.cfg["paths"].as_array().context("Missing OTLP paths")?;
        let version = env!("CARGO_PKG_VERSION").split('-').next().unwrap();
        let envelope = |spans: &[Value]| json!({"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":self.cfg["serviceName"]}},{"key":"service.version","value":{"stringValue":version}}]},"scopeSpans":[{"scope":{"name":"omniroute.log-export"},"spans":spans}]}]});
        let base = serde_json::to_vec(&envelope(&[]))?.len();
        let mut spans = vec![];
        for row in records.iter().filter(|r| paths.contains(&r["path"])) {
            let span = self.span(row)?;
            let size = serde_json::to_vec(&span)?.len();
            ensure!(
                base + size <= MAX_BYTES,
                "OTLP span exceeds the request size limit; reduce maxBodyBytes"
            );
            spans.push((span, size));
        }
        let mut batch = vec![];
        let mut bytes = base;
        for (span, size) in spans {
            if batch.len() >= 500 || bytes + size + 1 > MAX_BYTES && !batch.is_empty() {
                self.post(serde_json::to_vec(&envelope(&batch))?, batch.len())
                    .await?;
                batch.clear();
                bytes = base;
            }
            bytes += size + usize::from(!batch.is_empty());
            batch.push(span);
        }
        if !batch.is_empty() {
            self.post(serde_json::to_vec(&envelope(&batch))?, batch.len())
                .await?;
        }
        Ok(())
    }
}
