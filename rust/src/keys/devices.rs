// Per-key, in-memory observations only. Keep neither the raw key nor the client address.
use super::*;
use axum::{extract::Path, http::HeaderMap};
use sha2::{Digest, Sha256};
use std::sync::Mutex;

pub(crate) struct Device {
    hash: [u8; 32],
    ip: String,
    agent: String,
    seen: i64,
}

fn mask(ip: &str) -> String {
    if ip == "unknown" || ip.is_empty() {
        return "unknown".into();
    }
    let parts = ip.split('.').collect::<Vec<_>>();
    if parts.len() == 4
        && parts
            .iter()
            .all(|s| (1..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return format!("{}.{}.x.x", parts[0], parts[1]);
    }
    if ip.contains(':') {
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return "masked".into();
        }
        if ip.contains('.') {
            return mask(ip.rsplit(':').next().unwrap_or_default());
        }
        let groups = ip
            .split(':')
            .filter(|s| !s.is_empty())
            .take(3)
            .collect::<Vec<_>>()
            .join(":");
        if groups.is_empty() {
            return "unknown".into();
        }
        return format!("{groups}:...");
    }
    "masked".into()
}
impl Device {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        let read = |name: &str| {
            headers
                .get(name)
                .and_then(|h| h.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let ip = ["cf-connecting-ip", "x-real-ip", "fastly-client-ip"]
            .into_iter()
            .find_map(read)
            .or_else(|| {
                read("x-forwarded-for")?
                    .split(',')
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("unknown");
        let ua = read("user-agent").unwrap_or("unknown");
        let hash = Sha256::new()
            .chain_update(ip)
            .chain_update(b"|")
            .chain_update(ua)
            .finalize()
            .into();
        // HeaderValue::to_str restricts the input to visible ASCII.
        let agent = if ua.len() > 256 {
            format!("{}...", &ua[..256])
        } else {
            ua.into()
        };
        Self {
            hash,
            ip: mask(ip),
            agent,
            seen: 0,
        }
    }
}
#[derive(Default)]
struct Store {
    keys: HashMap<String, Vec<Device>>,
    total: usize,
}
impl Store {
    fn expire(&mut self, cutoff: i64) {
        self.keys.retain(|_, rows| {
            let before = rows.len();
            rows.retain(|d| d.seen >= cutoff);
            self.total -= before - rows.len();
            !rows.is_empty()
        });
    }
    fn insert(&mut self, id: &str, device: Device, per_key: usize, total: usize) {
        if let Some(rows) = self.keys.get_mut(id) {
            if let Some(record) = rows.iter_mut().find(|d| d.hash == device.hash) {
                record.seen = device.seen;
                return;
            }
            if rows.len() >= per_key {
                let oldest = rows
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, d)| d.seen)
                    .unwrap()
                    .0;
                rows.remove(oldest);
                self.total -= 1;
            }
        }
        if self.total >= total
            && let Some((owner, index, _)) = self
                .keys
                .iter()
                .flat_map(|(owner, rows)| {
                    rows.iter()
                        .enumerate()
                        .map(move |(i, d)| (owner, i, d.seen))
                })
                .min_by_key(|(_, _, time)| *time)
        {
            let owner = owner.clone();
            let rows = self.keys.get_mut(&owner).unwrap();
            rows.remove(index);
            if rows.is_empty() {
                self.keys.remove(&owner);
            }
            self.total -= 1;
        }
        self.keys.entry(id.to_owned()).or_default().push(device);
        self.total += 1;
    }
}
pub(crate) struct Tracker {
    store: Mutex<Store>,
    ttl: i64,
    per_key: usize,
    total: usize,
}
impl Default for Tracker {
    fn default() -> Self {
        let number = |name: &str, default: usize| {
            env::var(name)
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(default)
        };
        Self {
            store: Mutex::default(),
            ttl: number("DEVICE_TRACKER_TTL_MS", 1_800_000)
                .try_into()
                .unwrap_or(i64::MAX),
            per_key: number("DEVICE_TRACKER_MAX_DEVICES_PER_KEY", 1000),
            total: number("DEVICE_TRACKER_MAX_TOTAL_DEVICES", 10000),
        }
    }
}
impl Tracker {
    pub(crate) fn cleanup(&self) {
        self.store.lock().unwrap().expire(
            chrono::Utc::now()
                .timestamp_millis()
                .saturating_sub(self.ttl),
        );
    }
    pub(crate) fn record(&self, id: &str, mut device: Device) {
        if id.is_empty() {
            return;
        }
        let mut store = self.store.lock().unwrap();
        device.seen = chrono::Utc::now().timestamp_millis();
        store.expire(device.seen.saturating_sub(self.ttl));
        store.insert(id, device, self.per_key, self.total);
    }
    fn details(&self, id: &str) -> Vec<Value> {
        let mut store = self.store.lock().unwrap();
        store.expire(
            chrono::Utc::now()
                .timestamp_millis()
                .saturating_sub(self.ttl),
        );
        store.keys.get(id).into_iter().flatten().map(|d|
            json!({"ip":d.ip,"fingerprint":hex::encode(&d.hash[..6]),"userAgent":d.agent,"lastSeen":d.seen})
        ).collect()
    }
}
pub(crate) async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let key = id.clone();
    match app.store.run(move|db|Ok(db.query_row("SELECT name FROM api_keys WHERE id=?",[key],|r|r.get::<_,String>(0)).optional()?)).await {
        Ok(Some(name))=>{
            let devices=app.server.as_ref().unwrap().key_devices.details(&id);
            Json(json!({"keyId":id,"name":name,"count":devices.len(),"devices":devices})).into_response()
        },
        Ok(None)=>(StatusCode::NOT_FOUND,Json(json!({"error":{"message":"Key not found","type":"invalid_request_error","code":"model_not_found"}}))).into_response(),
        Err(e)=>internal(e)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_addresses_never_expose_embedded_ipv4() {
        assert_eq!(mask("::ffff:192.0.2.75"), "192.0.x.x");
        assert_eq!(mask("192.0.2.75:4567"), "masked");
        assert_eq!(mask("invalid:header:value"), "masked");
    }
    #[test]
    fn device_limits_refresh_and_exact_expiry() {
        let device = |n, seen| Device {
            hash: [n; 32],
            ip: "masked".into(),
            agent: "test".into(),
            seen,
        };
        let mut s = Store::default();
        for (id, n, seen) in [
            ("a", 1, 10),
            ("a", 2, 11),
            ("a", 1, 12),
            ("a", 3, 13),
            ("b", 4, 14),
        ] {
            s.insert(id, device(n, seen), 2, 3);
        }
        assert_eq!(
            s.keys["a"].iter().map(|d| d.seen).collect::<Vec<_>>(),
            [12, 13]
        );
        s.insert("c", device(5, 15), 2, 3);
        assert_eq!(s.keys["a"][0].seen, 13);
        assert_eq!(s.total, 3);
        s.expire(14);
        assert!(!s.keys.contains_key("a"));
        assert_eq!(s.total, 2);
        s.expire(16);
        assert!(s.keys.is_empty());
        assert_eq!(s.total, 0);
    }
}
