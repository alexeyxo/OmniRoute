use super::*;
use axum::{extract::Query, http::Method};
use std::collections::{BTreeMap, VecDeque};
use tokio::sync::oneshot;

#[derive(Default)]
struct Gate {
    limit: u64,
    running: u64,
    queued: usize,
}
struct Waiter {
    id: u64,
    keys: Vec<String>,
    wake: oneshot::Sender<()>,
}
#[derive(Default)]
struct Book {
    seq: u64,
    epoch: u64,
    gates: BTreeMap<String, Gate>,
    queue: VecDeque<Waiter>,
}
#[derive(Default, Clone)]
pub(crate) struct Admission(Arc<std::sync::Mutex<Book>>);
pub(crate) struct Ticket {
    owner: Admission,
    id: u64,
    epoch: u64,
    keys: Vec<String>,
}

impl Book {
    fn available(&self, keys: &[String]) -> bool {
        keys.iter()
            .all(|k| self.gates[k].running < self.gates[k].limit)
    }
    fn reserve(&mut self, keys: &[String]) {
        for k in keys {
            self.gates.get_mut(k).unwrap().running += 1;
        }
    }
    // Do not reserve a parent slot while waiting for a saturated child.
    // Among requests eligible for every gate, the earliest arrival wins.
    fn drain(&mut self) {
        for _ in 0..self.queue.len() {
            let w = self.queue.pop_front().unwrap();
            if !self.available(&w.keys) {
                self.queue.push_back(w);
                continue;
            }
            for k in &w.keys {
                self.gates.get_mut(k).unwrap().queued -= 1;
            }
            self.reserve(&w.keys);
            let _ = w.wake.send(());
        }
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        let mut book = self.owner.0.lock().unwrap();
        if self.epoch != book.epoch {
            return;
        }
        let waiting = book.queue.iter().position(|w| w.id == self.id);
        if let Some(i) = waiting {
            book.queue.remove(i);
        }
        for k in &self.keys {
            let gate = book.gates.get_mut(k).unwrap();
            if waiting.is_some() {
                gate.queued -= 1;
            } else {
                gate.running -= 1;
            }
            if gate.running == 0 && gate.queued == 0 {
                book.gates.remove(k);
            }
        }
        book.drain();
    }
}
impl Admission {
    pub(crate) fn stats(&self) -> Value {
        let book = self.0.lock().unwrap();
        let mut result = json!({});
        for (key, g) in &book.gates {
            result[key] = json!({"running":g.running,"queued":g.queued,"maxConcurrency":g.limit,"blockedUntil":null});
        }
        result
    }
    fn reset(&self) {
        let mut book = self.0.lock().unwrap();
        book.epoch = book.epoch.wrapping_add(1);
        book.queue.clear();
        book.gates.clear();
    }
    async fn enter(
        &self,
        limits: Vec<(String, u64)>,
        depth: usize,
        wait: Duration,
    ) -> Result<Ticket> {
        let (ticket, woken) = {
            let mut book = self.0.lock().unwrap();
            let mut keys = Vec::new();
            for (key, cap) in limits {
                book.gates.entry(key.clone()).or_default().limit = cap;
                keys.push(key);
            }
            book.drain();
            if !book.available(&keys)
                && depth > 0
                && keys.iter().any(|k| book.gates[k].queued >= depth)
            {
                book.gates.retain(|_, g| g.running > 0 || g.queued > 0);
                anyhow::bail!("Semaphore queue full");
            }
            book.seq += 1;
            let ticket = Ticket {
                owner: self.clone(),
                id: book.seq,
                epoch: book.epoch,
                keys,
            };
            if book.available(&ticket.keys) {
                book.reserve(&ticket.keys);
                return Ok(ticket);
            }
            let (wake, woken) = oneshot::channel();
            for k in &ticket.keys {
                book.gates.get_mut(k).unwrap().queued += 1;
            }
            book.queue.push_back(Waiter {
                id: ticket.id,
                keys: ticket.keys.clone(),
                wake,
            });
            (ticket, woken)
        };
        // Dropping a timed out or cancelled future releases the ticket too.
        tokio::time::timeout(wait, woken)
            .await
            .map_err(|_| anyhow::anyhow!("Semaphore timeout"))?
            .map_err(|_| anyhow::anyhow!("Semaphore reset"))?;
        Ok(ticket)
    }
    pub(crate) async fn acquire(
        &self,
        p: &config::Provider,
        model: &str,
        settings: &BTreeMap<String, Value>,
    ) -> Result<Option<Ticket>> {
        let Some(id) = p.connection.as_deref() else {
            return Ok(None);
        };
        let profile = settings.get("resilienceSettings").unwrap_or(&Value::Null);
        let queue = &profile["requestQueue"];
        let overrides = &p.limit_overrides;
        let mut caps = Vec::new();
        if let Some(n) = queue["globalConcurrentRequests"]
            .as_u64()
            .filter(|n| *n > 0)
        {
            caps.push(("global".into(), n));
        }
        if let Some(n) = profile["providerQuotaOverrides"][&p.id]["providerConcurrency"]
            .as_u64()
            .filter(|n| *n > 0)
        {
            caps.push((format!("provider:{}", p.id), n));
        }
        if p.max_concurrent != Some(-1) {
            let n = overrides["maxConcurrent"]
                .as_i64()
                .filter(|n| p.paced && *n > 0)
                .or(p.max_concurrent);
            if let Some(n) = n.filter(|n| *n > 0) {
                caps.push((format!("{}:{id}", p.id), n as u64));
            }
        }
        if let Some(n) = overrides["modelConcurrency"][model]
            .as_u64()
            .filter(|n| *n > 0)
        {
            caps.push((format!("{}:{id}:model:{model}", p.id), n));
        }
        if caps.is_empty() {
            return Ok(None);
        }
        let ms = overrides["maxWaitMs"]
            .as_u64()
            .filter(|n| *n > 0)
            .or_else(|| queue["maxWaitMs"].as_u64())
            .unwrap_or(30000);
        let depth = queue["maxQueueDepth"].as_u64().unwrap_or_default() as usize;
        self.enter(caps, depth, Duration::from_millis(ms))
            .await
            .map(Some)
    }
}

pub(crate) async fn handle(
    State(app): State<App>,
    method: Method,
    Query(q): Query<Vec<(String, String)>>,
) -> Response {
    let server = app.server.as_ref().unwrap();
    if method == Method::GET {
        return Json(json!({"timestamp":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),
            "rateLimits":server.pace.overview().await,"comboQueues":{},"semaphores":server.admission.stats(),"adaptiveConnectionLimits":{}})).into_response();
    }
    if q.iter()
        .find(|(k, _)| k == "action")
        .is_some_and(|(_, v)| v == "reset-semaphores")
    {
        server.admission.reset();
        return Json(json!({"ok":true,"action":"reset-semaphores"})).into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":"unknown action"})),
    )
        .into_response()
}

pub(crate) fn validate(patch: &mut Value) -> Result<(), &'static str> {
    fn number(v: &mut Value, min: i64, max: i64) -> Result<(), &'static str> {
        let n = v
            .as_i64()
            .or_else(|| v.as_str()?.trim().parse().ok())
            .filter(|n| *n >= min && *n <= max)
            .ok_or("Invalid concurrency limit")?;
        *v = json!(n);
        Ok(())
    }
    if let Some(v) = patch.get_mut("maxConcurrent").filter(|v| !v.is_null()) {
        number(v, -1, i64::MAX)?;
    }
    let Some(v) = patch.get_mut("rateLimitOverrides").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let fields = v.as_object_mut().ok_or("Invalid rateLimitOverrides")?;
    if fields
        .get("modelConcurrency")
        .is_some_and(|v| v.is_null() || v.as_object().is_some_and(|m| m.is_empty()))
    {
        fields.remove("modelConcurrency");
    }
    for (name, item) in fields.iter_mut() {
        let max = match name.as_str() {
            "rpm" => 1_000_000,
            "rpd" => 10_000_000,
            "tpm" => 100_000_000,
            "tpd" => 10_000_000_000,
            "maxWaitMs" => 120_000,
            "executionMaxWaitMs" => 600_000,
            "minTime" => 60_000,
            "maxConcurrent" | "newSessionMaxConcurrent" => 10_000,
            "modelConcurrency" => {
                for (key, cap) in item.as_object_mut().ok_or("Invalid modelConcurrency")? {
                    if key.is_empty() || key.encode_utf16().count() > 128 {
                        return Err("Invalid model name");
                    }
                    number(cap, 1, 10_000)?;
                }
                continue;
            }
            _ => return Err("Unknown rateLimitOverrides field"),
        };
        number(item, 0, max)?;
    }
    if fields.is_empty() {
        *v = Value::Null;
    }
    Ok(())
}

#[tokio::test]
async fn queue_order_cancellation_and_reset() {
    let manager = Admission::default();
    let caps = |name: &str| vec![("global".into(), 2), (name.to_string(), 1)];
    let wait = Duration::from_secs(2);
    let owner = manager.enter(caps("model-A"), 1, wait).await.unwrap();
    let mut waiting = Box::pin(manager.enter(caps("model-A"), 1, wait));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert!(manager.enter(caps("model-A"), 1, wait).await.is_err());
    let other = manager.enter(caps("model-B"), 1, wait).await.unwrap();
    assert_eq!(manager.stats()["global"]["running"], 2);
    drop(waiting);
    assert_eq!(manager.stats()["global"]["queued"], 0);
    assert!(
        manager
            .enter(caps("model-A"), 1, Duration::from_millis(1))
            .await
            .is_err()
    );
    let mut next = Box::pin(manager.enter(caps("model-A"), 1, wait));
    assert!(futures_util::poll!(&mut next).is_pending());
    drop(owner);
    let acquired = next.await.unwrap();
    let mut cancelled = Box::pin(manager.enter(caps("model-A"), 1, wait));
    assert!(futures_util::poll!(&mut cancelled).is_pending());
    manager.reset();
    assert!(cancelled.await.is_err());
    let fresh = manager.enter(caps("model-A"), 1, wait).await.unwrap();
    drop((other, acquired));
    assert_eq!(manager.stats()["global"]["running"], 1);
    drop(fresh);
    assert_eq!(manager.stats(), json!({}));
}
