use super::*;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    sync::Weak,
    time::Instant,
};
use tokio::sync::OwnedMutexGuard;
type Key = [u8; 32];
const MAX_BYTES: usize = 32 * 1024 * 1024;
#[derive(Default)]
pub struct Cache(Mutex<Inner>);
#[derive(Default)]
struct Inner {
    entries: HashMap<Key, (Instant, Vec<u8>)>,
    fifo: VecDeque<Key>,
    gates: HashMap<Key, Weak<Mutex<()>>>,
    bytes: usize,
    hits: u64,
    misses: u64,
}
impl Inner {
    fn remove(&mut self, key: &Key) {
        if let Some((_, v)) = self.entries.remove(key) {
            self.bytes -= v.len();
        }
    }
    fn purge(&mut self) {
        let now = Instant::now();
        self.entries.retain(|_, (exp, v)| {
            if *exp > now {
                true
            } else {
                self.bytes -= v.len();
                false
            }
        });
        self.fifo.retain(|k| self.entries.contains_key(k));
        self.gates.retain(|_, g| g.strong_count() > 0);
    }
}
pub fn key(body: &Value, name: &str, conn: &str, policy: Option<&keys::Policy>, limit: u64) -> Key {
    let mut fields = body.clone();
    let normalized = icu_normalizer::ComposingNormalizer::new_nfkc()
        .normalize(body["query"].as_str().unwrap_or_default())
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    fields["query"] = json!(normalized);
    fields["provider"] = json!(name);
    fields["max_results"] = json!(limit);
    fields["search_type"] = json!(body["search_type"].as_str().unwrap_or("web"));
    fields["offset"] = json!(body["offset"].as_u64().unwrap_or(0));
    Sha256::digest(serde_json::to_vec(&(fields, conn, policy.map(|p| &p.id))).unwrap()).into()
}
pub enum Lookup {
    Hit(Value),
    Miss(OwnedMutexGuard<()>),
    Bypass,
}
impl Cache {
    pub async fn stats(&self) -> Value {
        let mut cache = self.0.lock().await;
        cache.purge();
        json!({"size":cache.entries.len(),"hits":cache.hits,"misses":cache.misses})
    }
    pub async fn lookup(&self, k: Key) -> Lookup {
        let gate = {
            let mut inner = self.0.lock().await;
            if inner.gates.len() >= 1024 {
                inner.purge();
            }
            if let Some(lock) = inner.gates.get(&k).and_then(Weak::upgrade) {
                lock
            } else if inner.gates.len() >= 1024 {
                return Lookup::Bypass;
            } else {
                let lock = Arc::new(Mutex::new(()));
                inner.gates.insert(k, Arc::downgrade(&lock));
                lock
            }
        };
        let lock = gate.lock_owned().await;
        let mut inner = self.0.lock().await;
        if let Some((expires, raw)) = inner.entries.get(&k)
            && *expires > Instant::now()
            && let Ok(value) = serde_json::from_slice(raw)
        {
            inner.hits += 1;
            return Lookup::Hit(value);
        }
        inner.misses += 1;
        Lookup::Miss(lock)
    }
    pub async fn save(&self, k: Key, v: &Value, ttl: Duration, _lock: OwnedMutexGuard<()>) {
        let raw = serde_json::to_vec(v).unwrap();
        if ttl.is_zero() || raw.len() > 1024 * 1024 {
            return;
        }
        let mut inner = self.0.lock().await;
        inner.purge();
        while inner.entries.len() >= 5000 || inner.bytes + raw.len() > MAX_BYTES {
            let Some(old) = inner.fifo.pop_front() else {
                break;
            };
            inner.remove(&old);
        }
        inner.bytes += raw.len();
        inner.fifo.push_back(k);
        inner.entries.insert(k, (Instant::now() + ttl, raw));
    }
}
#[tokio::test]
async fn simultaneous_queries_and_expiry() {
    let cache = Arc::new(Cache::default());
    let q = json!({"query":"ＳＥＡＲＣＨ  ABC  "});
    let k = key(&q, "one", "conn", None, 5);
    assert_eq!(
        k,
        key(&json!({"query":"search abc"}), "one", "conn", None, 5)
    );
    assert_ne!(k, key(&q, "one", "other", None, 5));
    let policy = keys::Policy {
        exclusive: false,
        restrictions: Default::default(),
        token_limits: false,
        groups: None,
        quotas: Default::default(),
        budget_denial: None,
        billing_team: None,
        id: "key".to_string(),
        name: "".to_string(),
        no_log: false,
        provider: None,
        models: vec![],
        connections: vec![],
    };
    assert_ne!(k, key(&q, "one", "conn", Some(&policy), 5));
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let cache = cache.clone();
        jobs.spawn(async move {
            match cache.lookup(k).await {
                Lookup::Miss(lock) => {
                    tokio::task::yield_now().await;
                    cache
                        .save(k, &json!({"ok":true}), Duration::from_secs(60), lock)
                        .await;
                }
                Lookup::Hit(v) => assert_eq!(v["ok"], true),
                Lookup::Bypass => panic!("unexpected bypass"),
            }
        });
    }
    while let Some(r) = jobs.join_next().await {
        r.unwrap()
    }
    assert_eq!(cache.stats().await, json!({"hits":7,"misses":1,"size":1}));
    cache.0.lock().await.entries.get_mut(&k).unwrap().0 = Instant::now();
    assert!(matches!(cache.lookup(k).await, Lookup::Miss(_)));
    assert_eq!(cache.stats().await["size"], 0);
}
