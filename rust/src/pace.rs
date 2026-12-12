// Native counterpart to DEFAULT_API_LIMITS in open-sse/config/constants.ts.
// The release interval is measured between starts, not between response bodies.
pub(crate) mod admission;
use super::*;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
#[derive(Clone, Copy, PartialEq, Eq)]
struct Rate {
    rpm: u32,
    gap: Duration,
    slots: usize,
}
impl Rate {
    fn read(defaults: Option<&Value>) -> Self {
        let d = defaults.unwrap_or(&Value::Null);
        Self {
            rpm: d["requestsPerMinute"]
                .as_u64()
                .unwrap_or(60)
                .clamp(1, 60000) as u32,
            gap: Duration::from_millis(
                d["minTimeBetweenRequests"]
                    .as_u64()
                    .unwrap_or(350)
                    .min(60000),
            ),
            slots: d["concurrentRequests"].as_u64().unwrap_or(6).clamp(1, 1024) as usize,
        }
    }
}
const PERIOD: Duration = Duration::from_secs(60);
#[derive(Default)]
pub struct Limits(Mutex<HashMap<String, Option<Arc<Gate>>>>);
struct Gate {
    rate: Rate,
    slots: Arc<Semaphore>,
    window: Mutex<Window>,
    waiting: AtomicUsize,
}
struct Window {
    rate: Rate,
    next: Instant,
    reset: Instant,
    left: u32,
}
impl Window {
    fn new(now: Instant, rate: Rate) -> Self {
        Self {
            rate,
            next: now,
            reset: now + PERIOD,
            left: rate.rpm,
        }
    }
    fn reserve(&mut self, now: Instant) -> Instant {
        let mut at = now.max(self.next);
        if self.left == 0 {
            at = at.max(self.reset)
        }
        if at >= self.reset {
            self.left = self.rate.rpm;
            self.reset = at + PERIOD
        }
        self.left -= 1;
        self.next = at + self.rate.gap;
        at
    }
}
impl Default for Gate {
    fn default() -> Self {
        Self::new(Rate::read(None))
    }
}
impl Gate {
    fn new(rate: Rate) -> Self {
        Self {
            rate,
            slots: Arc::new(Semaphore::new(rate.slots)),
            window: Mutex::new(Window::new(Instant::now(), rate)),
            waiting: AtomicUsize::new(0),
        }
    }
}
struct Queue<'a>(&'a AtomicUsize);
impl Drop for Queue<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
impl Limits {
    pub async fn overview(&self) -> Value {
        let mut overview = json!({});
        for (id, gate) in self.0.lock().await.iter() {
            if let Some(gate) = gate {
                let running = gate.rate.slots - gate.slots.available_permits();
                overview[id] = json!({"queued":gate.waiting.load(Ordering::Relaxed),"running":running,"executing":running});
            }
        }
        overview
    }
    pub async fn acquire(
        &self,
        id: &str,
        enabled: bool,
        defaults: Option<&Value>,
    ) -> Result<Option<OwnedSemaphorePermit>> {
        let rate = Rate::read(defaults);
        let gate = {
            let mut map = self.0.lock().await;
            let current = map
                .entry(id.into())
                .or_insert_with(|| enabled.then(|| Arc::new(Gate::new(rate))));
            if current.as_ref().is_some_and(|g| g.rate != rate) {
                *current = Some(Arc::new(Gate::new(rate)));
            }
            current.clone()
        };
        let Some(gate) = gate else { return Ok(None) };
        gate.waiting.fetch_add(1, Ordering::Relaxed);
        let _queued = Queue(&gate.waiting);
        tokio::time::timeout(Duration::from_secs(65), async {
            let mut window = gate.window.lock().await;
            let mut next = Window { ..*window };
            let at = next.reserve(Instant::now());
            tokio::time::sleep_until(at).await;
            let permit = gate.slots.clone().acquire_owned().await?;
            next.next = Instant::now() + gate.rate.gap;
            *window = next;
            Ok(Some(permit))
        })
        .await?
    }
}
pub async fn toggle(State(app): State<App>, Json(v): Json<Value>) -> Response {
    let (Some(id), Some(enabled)) = (v["connectionId"].as_str(), v["enabled"].as_bool()) else {
        return bad("Expected connectionId and enabled");
    };
    let key = id.to_owned();
    match app
        .store
        .run(move |db| {
            Ok(db.execute(
                "UPDATE provider_connections SET rate_limit_protection=? WHERE id=?",
                rusqlite::params![enabled, key],
            )?)
        })
        .await
    {
        Ok(0) => return admin::missing(),
        Err(e) => return internal(e),
        _ => {}
    }
    let mut entries = app.server.as_ref().unwrap().pace.0.lock().await;
    let item = entries.entry(id.to_string()).or_default();
    if enabled != item.is_some() {
        *item = enabled.then(Arc::default)
    }
    Json(json!({"success":true,"connectionId":id,"enabled":enabled})).into_response()
}
pub async fn read(State(app): State<App>) -> Response {
    let data=app.store.run(|db|{
        Ok((native::rows(db,"SELECT id,id connection_id,provider,name,auth_type,rate_limited_until,rate_limit_protection FROM provider_connections",[])?,native::rows(db,"SELECT * FROM domain_lockout_state",[])?))
    }).await;
    let (mut rows, locks) = match data {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let entries = app.server.as_ref().unwrap().pace.0.lock().await;
    for row in &mut rows {
        let gate = entries.get(row["id"].as_str().unwrap_or_default());
        let auto = row["authType"] == "apikey"
            || row["rateLimitProtection"] == 1
            || row["rateLimitProtection"] == true;
        row["enabled"] = json!(gate.map_or(auto, Option::is_some));
        row["rateLimitProtection"] =
            json!(row["rateLimitProtection"] == 1 || row["rateLimitProtection"] == true);
        let active = gate.and_then(Option::as_ref);
        row["active"] = json!(active.is_some());
        row["queued"] = json!(active.map_or(0, |g| g.waiting.load(Ordering::Relaxed)));
        row["running"] = json!(active.map_or(0, |g| g.rate.slots - g.slots.available_permits()));
    }
    drop(entries);
    let overview = app.server.as_ref().unwrap().pace.overview().await;
    Json(json!({"connections":rows,"overview":overview,"lockouts":locks,"cacheStats":app.server.as_ref().unwrap().signatures.stats()})).into_response()
}
#[test]
fn spacing_and_reservoir() {
    let now = Instant::now();
    let rate = Rate::read(None);
    let mut w = Window::new(now, rate);
    assert_eq!(rate.rpm, 60);
    assert_eq!(rate.gap, Duration::from_millis(350));
    assert_eq!(rate.slots, 6);
    for n in 0..rate.rpm {
        assert_eq!(w.reserve(now), now + rate.gap * n);
    }
    assert_eq!(w.reserve(now), now + PERIOD);
    assert_eq!(w.reserve(now + PERIOD * 3), now + PERIOD * 3);
}

#[test]
fn profile_limits() {
    let now = Instant::now();
    let rate = Rate::read(Some(
        &json!({"requestsPerMinute":2,"minTimeBetweenRequests":10,"concurrentRequests":1}),
    ));
    let mut w = Window::new(now, rate);
    assert_eq!(Gate::new(rate).slots.available_permits(), 1);
    assert_eq!(w.reserve(now), now);
    assert_eq!(w.reserve(now), now + Duration::from_millis(10));
    assert_eq!(w.reserve(now), now + PERIOD);
}
