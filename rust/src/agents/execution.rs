use super::*;
use axum::response::sse::{Event, KeepAlive, Sse};
use std::convert::Infallible;

fn messages(args: &Value) -> Option<Value> {
    if let Some(v) = args["messages"]
        .as_array()
        .or_else(|| args["message"].as_array())
    {
        return (!v.is_empty()).then(|| json!(v));
    }
    let message = &args["message"];
    let content = if let Some(text) = message["content"].as_str() {
        text.to_owned()
    } else {
        message["parts"]
            .as_array()?
            .iter()
            .filter_map(|v| v["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    (!content.is_empty()).then(|| json!([{"role":"user","content":content}]))
}

async fn quota(app: &App, query: &str, policy: Option<keys::Policy>) -> Result<(String, Value)> {
    let q = query.to_lowercase();
    let s = app.current().await?;
    if q.contains("free") || q.contains("suggest") {
        let names = s
            .combos
            .iter()
            .filter(|c| {
                let name = c.name.to_lowercase();
                (name.contains("free") || name.contains("gratis"))
                    && policy.as_ref().is_none_or(|p| {
                        p.allows(&c.name) && p.provider.is_none() && p.connections.is_empty()
                    })
            })
            .map(|c| format!("- **{}** (ID: {})", c.name, c.id))
            .collect::<Vec<_>>();
        let text = if names.is_empty() {
            "No free combos configured. Consider adding providers with free tiers (Gemini, Groq, etc.).".into()
        } else {
            format!("**Free combos available:**\n{}", names.join("\n"))
        };
        return Ok((
            text,
            json!({"queryType":"free_suggestion","freeCombos":names.len()}),
        ));
    }
    let result = app
        .store
        .run(|db| resilience::quota(db, &Default::default()))
        .await?;
    let mut list = result["providers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| {
            policy.as_ref().is_none_or(|p| {
                let id = v["connectionId"].as_str().unwrap_or_default();
                p.provider
                    .as_ref()
                    .is_none_or(|name| v["provider"] == *name)
                    && (p.connections.is_empty() || p.connections.iter().any(|c| c == id))
                    && (p.models.is_empty()
                        || s.routes.providers.iter().any(|r| {
                            r.connection.as_deref() == Some(id)
                                && p.models.iter().any(|m| {
                                    m == "*"
                                        || m.split_once('/').is_some_and(|(name, _)| {
                                            name == r.alias || name == r.id
                                        })
                                })
                        }))
            })
        })
        .collect::<Vec<_>>();
    let provider = |v: &&Value| v["provider"].as_str().unwrap_or_default().to_owned();
    if ["ranking", "most quota", "best"]
        .iter()
        .any(|t| q.contains(t))
    {
        let remaining = |v: &&Value| v["percentRemaining"].as_f64().unwrap_or(f64::INFINITY);
        list.sort_by(|a, b| remaining(b).total_cmp(&remaining(a)));
        let lines = list
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let pct = remaining(v);
                let label = if pct.is_finite() {
                    format!("{pct} remaining ({pct:.0}%)")
                } else {
                    "unlimited remaining (n/a)".into()
                };
                format!("{}. **{}** — {label}", i + 1, provider(v))
            })
            .collect::<Vec<_>>();
        return Ok((
            format!(
                "**Quota Ranking (most available first):**\n{}",
                lines.join("\n")
            ),
            json!({"queryType":"ranking","providers":list.iter().map(provider).collect::<Vec<_>>()}),
        ));
    }
    let total = |field: &str| list.iter().filter_map(|v| v[field].as_f64()).sum::<f64>();
    let mut text = format!(
        "**Quota Summary ({} providers):**\n- Total used: {} / {}",
        list.len(),
        total("quotaUsed"),
        total("quotaTotal")
    );
    let mut warnings = vec![];
    for v in &list {
        let used = v["quotaUsed"].as_f64().unwrap_or_default();
        let limit = v["quotaTotal"]
            .as_f64()
            .map(|x| x.to_string())
            .unwrap_or_else(|| "∞".into());
        text.push_str(&format!(
            "\n- **{}:** {used} / {limit} ({})",
            provider(v),
            v["tokenStatus"].as_str().unwrap_or("unknown")
        ));
        if v["percentRemaining"].as_f64().is_some_and(|n| n <= 10.) {
            warnings.push(provider(v))
        }
    }
    if !warnings.is_empty() {
        text.push_str(&format!(
            "\n\n⚠️ **Warning:** {} at or below 10% remaining",
            warnings.join(", ")
        ))
    }
    Ok((
        text,
        json!({"queryType":"summary","providerCount":list.len(),"warnings":warnings.len()}),
    ))
}

struct Job {
    app: App,
    id: String,
    policy: Option<keys::Policy>,
    data: Value,
    skill: &'static str,
    done: bool,
}
// Closing the HTTP request also ends the upstream future and terminalizes the DB row.
impl Drop for Job {
    fn drop(&mut self) {
        if !self.done
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let app = self.app.clone();
            let id = self.id.clone();
            runtime.spawn(async move {
                let _ = app.store.run(move |db| task(db, &id, true)).await;
            });
        }
    }
}
impl Job {
    async fn execute(&self) -> Result<(String, Value)> {
        let messages = &self.data["messages"];
        if self.skill != "smart-routing" {
            let query = messages
                .as_array()
                .and_then(|m| m.last())
                .and_then(|v| v["content"].as_str())
                .unwrap_or("");
            let meta = self.data["metadata"].clone();
            let lower = query.to_lowercase();
            return match self.skill {
                "list-capabilities" => Ok(discovery::catalog()),
                "provider-discovery" => {
                    self.app
                        .store
                        .run(move |db| discovery::providers(db, &lower, &meta))
                        .await
                }
                "health-report" => insights::health(&self.app).await,
                "cost-analysis" => {
                    self.app
                        .store
                        .run(move |db| insights::cost(db, &lower, &meta))
                        .await
                }
                _ => quota(&self.app, query, self.policy.clone()).await,
            };
        }
        let model = self.data["model"].as_str().unwrap();
        let v = mcp::agent_chat(
            &self.app,
            model,
            messages,
            self.policy.clone(),
            "omniroute-a2a",
        )
        .await?;
        let r = &v["routing"];
        let provider = r["provider"].as_str().unwrap_or("unknown");
        let actual = r["cost"].as_f64().unwrap_or_default();
        let estimated = (v["response"]["tokens"]["prompt"]
            .as_f64()
            .unwrap_or_default()
            * 0.03)
            .round()
            / 10000.;
        let budget = self.data["metadata"]["budget"].as_f64();
        let allowed = budget.is_none_or(|b| actual <= b);
        let reason = if allowed {
            "within budget and quota limits".to_owned()
        } else {
            format!("cost ${actual} exceeds budget ${}", budget.unwrap())
        };
        let explanation = format!(
            "Selected {} via provider \"{provider}\" (latency: {}ms, cost: ${actual:.4})",
            v["response"]["model"].as_str().unwrap_or(model),
            r["latencyMs"]
        );
        let mut trace = vec![
            json!({"event":"primary_selected","provider":provider,"timestamp":chrono::Utc::now()}),
        ];
        if r["fallbacksTriggered"].as_u64().unwrap_or_default() > 0 {
            trace.push(json!({"event":"fallback_needed","provider":provider,"timestamp":chrono::Utc::now()}))
        }
        let metadata = json!({"routing_explanation":explanation,"cost_envelope":{"estimated":estimated,"actual":actual,"currency":"USD"},"resilience_trace":trace,"policy_verdict":{"allowed":allowed,"reason":reason}});
        Ok((
            v["response"]["content"].as_str().unwrap_or_default().into(),
            metadata,
        ))
    }
    async fn state(&self) -> Result<String> {
        use rusqlite::OptionalExtension;
        let id = self.id.clone();
        self.app
            .store
            .run(move |db| {
                Ok(db
                    .query_row("SELECT state FROM a2a_tasks WHERE id=?", [id], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                    .unwrap_or_else(|| "cancelled".into()))
            })
            .await
    }
    fn stopped(&self, state: &str) -> Value {
        let state = if state == "canceled" {
            "cancelled"
        } else {
            state
        };
        json!({"id":self.id,"state":state,"task":{"id":self.id,"state":state},"metadata":{"error":if state=="failed"{"Task expired"}else{"Cancelled"}}})
    }
    async fn run(mut self) -> Result<Value> {
        let key = self.id.clone();
        let result = {
            let future = tokio::time::timeout(Duration::from_secs(300), self.execute());
            tokio::pin!(future);
            loop {
                tokio::select! {
                    out=&mut future=>break out.unwrap_or_else(|_|Err(anyhow::anyhow!("Task expired"))),
                    _=tokio::time::sleep(Duration::from_millis(300))=>{
                        let state=self.state().await?;
                        if state!="working"{
                            return Ok(self.stopped(&state))
                        }
                    }
                }
            }
        };
        let (state, artifacts, metadata) = match result {
            Ok((text, meta)) => ("completed", json!([{"type":"text","content":text}]), meta),
            Err(_) => (
                "failed",
                json!([{"type":"error","content":"Skill execution failed"}]),
                json!({"error":"Skill execution failed"}),
            ),
        };
        let private = self.policy.as_ref().is_some_and(|p| p.no_log);
        let output = (!private).then(|| artifacts.to_string());
        let m = if private {
            Value::Null
        } else {
            metadata.clone()
        };
        let changed=self.app.store.run(move|db|{
            Ok(db.execute("UPDATE a2a_tasks SET state=?,output_json=?,cost_estimated=?,cost_actual=?,routing_explanation=?,resilience_trace=?,policy_verdict=?,updated_at=datetime('now'),completed_at=datetime('now') WHERE id=? AND state='working'",params![state,output,m["cost_envelope"]["estimated"].as_f64(),m["cost_envelope"]["actual"].as_f64(),m["routing_explanation"].as_str(),m.get("resilience_trace").map(Value::to_string),m.get("policy_verdict").map(Value::to_string),key])?)
        }).await?;
        self.done = true;
        if changed == 0 {
            return Ok(self.stopped(&self.state().await?));
        }
        Ok(
            json!({"id":self.id,"state":state,"task":{"id":self.id,"state":state},"status":{"state":state},"artifacts":artifacts,"metadata":metadata}),
        )
    }
}
fn event(params: Value) -> Result<Event, Infallible> {
    Ok(Event::default()
        .data(json!({"jsonrpc":"2.0","method":"message/stream","params":params}).to_string()))
}
pub(super) async fn start(
    app: App,
    id: &Value,
    args: &Value,
    policy: Option<keys::Policy>,
    stream: bool,
    v1: bool,
) -> Response {
    let skill = match args["skill"].as_str().unwrap_or("smart-routing") {
        "smart-routing" => "smart-routing",
        "quota-management" => "quota-management",
        "provider-discovery" => "provider-discovery",
        "list-capabilities" => "list-capabilities",
        "health-report" => "health-report",
        "cost-analysis" => "cost-analysis",
        _ => return rpc_error(id, -32601, "Unknown skill"),
    };
    let Some(messages) = messages(args) else {
        return rpc_error(id, -32602, "Missing messages");
    };
    let model = args["metadata"]["combo"]
        .as_str()
        .or_else(|| args["metadata"]["model"].as_str())
        .or_else(|| args["model"].as_str())
        .unwrap_or("auto");
    let data = json!({"model":model,"messages":messages,"metadata":args["metadata"]});
    let task_id = Uuid::new_v4().to_string();
    let key = task_id.clone();
    let owner = policy.as_ref().map(|p| p.id.clone());
    let input = (!policy.as_ref().is_some_and(|p| p.no_log)).then(|| data.to_string());
    if let Err(e)=app.store.run(move|db|{
        db.execute("INSERT INTO a2a_tasks(id,state,skill_id,input_json,api_key_id,expires_at) VALUES(?,'working',?,?,?,datetime('now','+5 minutes'))",params![key,skill,input,owner])?;Ok(())
    }).await{return internal(e)}
    let job = Job {
        app,
        id: task_id.clone(),
        policy,
        data,
        skill,
        done: false,
    };
    if !stream {
        return match job.run().await {
            Ok(v) if v["state"] == "failed" => rpc_error(id, -32603, "Skill execution failed"),
            Ok(v) if v1 => {
                let text = v["artifacts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a["content"].as_str())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let message =
                    json!({"role":"ROLE_AGENT","parts":[{"text":text,"mediaType":"text/plain"}]});
                let state = format!(
                    "TASK_STATE_{}",
                    v["state"].as_str().unwrap_or("failed").to_uppercase()
                );
                let mut task = json!({"id":v["id"],"status":{"state":state,"message":message},"artifacts":[message]});
                if let Some(context) = args["message"]["contextId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    task["contextId"] = json!(context)
                }
                rpc(id, json!({"task":task}))
            }
            Ok(v) => rpc(id, v),
            Err(e) => internal(e),
        };
    }
    struct ActiveStream(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for ActiveStream {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let counter = job.app.server.as_ref().unwrap().a2a_streams.clone();
    let events = async_stream::stream! {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _active = ActiveStream(counter);
        let result=job.run().await.unwrap_or_else(|_|json!({"state":"failed","metadata":{"error":"Skill execution failed"}}));
        if result["state"]=="completed"{
            yield event(json!({"task":{"id":task_id,"state":"working"},"chunk":result["artifacts"][0]}));
        }
        yield event(json!({"task":{"id":task_id,"state":result["state"]},"metadata":result["metadata"]}));
    };
    let sse = Sse::new(events).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("heartbeat"),
    );
    (
        [
            ("cache-control", "no-cache, no-transform"),
            ("x-accel-buffering", "no"),
        ],
        sse,
    )
        .into_response()
}
