// In-process result memo. Entries are FIFO, whereas the four time windows
// share the most recent 10,000 lookups independently of entry eviction.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
const CAPACITY: usize = 5000;
const HISTORY: usize = 10000;
const BYTE_LIMIT: usize = 64 * 1024 * 1024;
type Key = [u8; 32];

#[derive(Default)]
pub(crate) struct Memo(Mutex<Store>);
#[derive(Default)]
struct Store {
    values: HashMap<Key, Arc<[u8]>>,
    order: VecDeque<Key>,
    bytes: usize,
    recent: VecDeque<(Instant, bool)>,
    hits: u64,
    misses: u64,
}

fn rate(hits: u64, misses: u64) -> f64 {
    if hits + misses == 0 {
        return 0.0;
    }
    (hits as f64 / (hits + misses) as f64 * 10000.0).round() / 100.0
}
impl Store {
    fn get(&mut self, key: &Key) -> Option<Arc<[u8]>> {
        let value = self.values.get(key).cloned();
        if self.recent.len() == HISTORY {
            self.recent.pop_front();
        }
        self.recent.push_back((Instant::now(), value.is_some()));
        if value.is_some() {
            self.hits += 1
        } else {
            self.misses += 1
        }
        value
    }
    fn put(&mut self, key: Key, value: Arc<[u8]>) {
        if value.len() > BYTE_LIMIT || self.values.contains_key(&key) {
            return;
        }
        while self.values.len() >= CAPACITY || self.bytes + value.len() > BYTE_LIMIT {
            let Some(first) = self.order.pop_front() else {
                return;
            };
            if let Some(previous) = self.values.remove(&first) {
                self.bytes -= previous.len()
            }
        }
        self.bytes += value.len();
        self.order.push_back(key);
        self.values.insert(key, value);
    }
    fn snapshot(&self, now: Instant) -> Value {
        let mut windows = json!({});
        for (name, secs) in [("1m", 60), ("5m", 300), ("15m", 900), ("1h", 3600)] {
            let (mut hits, mut misses) = (0, 0);
            for &(when, hit) in self.recent.iter().rev() {
                if now.saturating_duration_since(when) > Duration::from_secs(secs) {
                    break;
                }
                if hit { hits += 1 } else { misses += 1 }
            }
            windows[name] = json!({"hits":hits,"misses":misses,"hitRate":rate(hits,misses)});
        }
        json!({"size":self.values.len(),"capacity":CAPACITY,"hits":self.hits,"misses":self.misses,"hitRate":rate(self.hits,self.misses),"windows":windows})
    }
}
impl Memo {
    // No request body, credential or output is used as a map key. The lock
    // never spans JSON conversion, filter execution or disk I/O.
    pub(super) fn run(
        &self,
        principal: &str,
        config: (&Value, &Value),
        structural: bool,
        body: &mut Value,
        compute: impl FnOnce(&mut Value),
    ) {
        if principal.is_empty() {
            return compute(body);
        }
        let mut hash = Sha256::new();
        if serde_json::to_writer(&mut hash, &("rtk", principal, config, structural, &*body))
            .is_err()
        {
            return compute(body);
        }
        let key = hash.finalize().into();
        let hit = self.0.lock().unwrap_or_else(|e| e.into_inner()).get(&key);
        if let Some(bytes) = hit
            && let Ok(cached) = serde_json::from_slice(&bytes)
        {
            *body = cached;
            return;
        }
        compute(body);
        if let Ok(bytes) = serde_json::to_vec(body) {
            let bytes = Arc::from(bytes);
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(key, bytes);
        }
    }
}

pub(super) async fn stats(State(app): State<App>) -> Response {
    let Some(server) = &app.server else {
        return unsupported();
    };
    let memo = server
        .compression_memo
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot(Instant::now());
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    (
        [(
            axum::http::header::CACHE_CONTROL,
            "no-store, no-cache, must-revalidate",
        )],
        Json(json!({"compression":{"memo":memo},"timestamp":timestamp})),
    )
        .into_response()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_windows_and_fifo() {
        let mut store = Store::default();
        let now = Instant::now();
        let key = [0; 32];
        assert!(store.get(&key).is_none());
        store.put(key, Arc::from([1u8]));
        for _ in 0..2 {
            assert!(store.get(&key).is_some());
        }
        let stats = store.snapshot(now + Duration::from_secs(90));
        assert_eq!(stats["windows"]["1m"]["hits"], 0);
        assert_eq!(stats["windows"]["5m"]["hitRate"], 66.67);
        assert_eq!(stats["hitRate"], 66.67);
        for i in 1..=CAPACITY {
            let mut id = key;
            id[..8].copy_from_slice(&(i as u64).to_le_bytes());
            store.put(id, Arc::from([1u8]));
        }
        assert!(store.get(&key).is_none());
        assert_eq!(store.bytes, CAPACITY);
        assert_eq!(store.order.len(), CAPACITY);
    }
}
