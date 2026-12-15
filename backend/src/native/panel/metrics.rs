use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

fn authorized(h: &HeaderMap) -> bool {
    let Ok(expected) = env::var("OBSERVABILITY_METRICS_ENDPOINT_PASSWORD") else {
        return false;
    };
    let Some((kind, encoded)) = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split_once(' '))
    else {
        return false;
    };
    let encoded = encoded.trim_start();
    let decoded;
    let got = if kind.eq_ignore_ascii_case("bearer") {
        encoded
    } else if kind.eq_ignore_ascii_case("basic") {
        let Ok(bytes) = STANDARD.decode(encoded) else {
            return false;
        };
        let Ok(s) = String::from_utf8(bytes) else {
            return false;
        };
        decoded = s;
        let Some((_, pass)) = decoded.split_once(':') else {
            return false;
        };
        pass
    } else {
        return false;
    };
    !expected.is_empty() && bool::from(Sha256::digest(got).ct_eq(&Sha256::digest(expected)))
}
fn label(s: &Value) -> String {
    s.as_str()
        .unwrap_or("unknown")
        .chars()
        .take(128)
        .collect::<String>()
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"")
}
fn render(db: &Connection, since: &str) -> Result<String> {
    let mut requests = String::from("# TYPE omniroute_requests_total counter\n");
    let mut tokens = String::from("# TYPE omniroute_tokens_total counter\n");
    let mut costs = String::from("# TYPE omniroute_cost_usd_total counter\n");
    let samples=rows(db,"SELECT coalesce(nullif(api_key_name,''),CASE WHEN api_key_id IS NULL THEN 'no-key' ELSE 'unknown-key' END) key_name,model,provider,
 CASE WHEN status='499' THEN 'aborted' WHEN success=0 OR CAST(status AS INTEGER)>=400 THEN 'error' WHEN tokens_input=0 AND tokens_output=0 THEN 'empty' ELSE 'ok' END outcome,
 count(*) requests,sum(tokens_input) prompt,sum(tokens_output) completion,sum(tokens_cache_read) cached,sum(tokens_cache_creation) cache_creation,sum(tokens_reasoning) reasoning,sum(coalesce(provider_cost_usd,calculated_cost_usd,c.cost,0)) usd
 FROM usage_history u LEFT JOIN native_cost c ON c.usage_id=u.id WHERE timestamp>=? GROUP BY key_name,model,provider,outcome ORDER BY min(u.id) LIMIT 256",[since])?;
    for row in samples {
        let labels = format!(
            "key_name=\"{}\",model=\"{}\",provider=\"{}\",endpoint=\"unknown\",status=\"{}\"",
            label(&row["keyName"]),
            label(&row["model"]),
            label(&row["provider"]),
            label(&row["outcome"])
        );
        requests.push_str(&format!(
            "omniroute_requests_total{{{labels}}} {}\n",
            row["requests"]
        ));
        for (key, name) in [
            ("prompt", "prompt"),
            ("completion", "completion"),
            ("cached", "cached"),
            ("cacheCreation", "cache_creation"),
            ("reasoning", "reasoning"),
        ] {
            if let Some(n) = row[key].as_i64().filter(|n| *n > 0) {
                tokens.push_str(&format!(
                    "omniroute_tokens_total{{{labels},type=\"{name}\"}} {n}\n"
                ))
            }
        }
        if let Some(n) = row["usd"].as_f64().filter(|n| *n > 0.) {
            costs.push_str(&format!("omniroute_cost_usd_total{{{labels}}} {n}\n"))
        }
    }
    Ok(requests + &tokens + &costs)
}
pub(super) async fn scrape(State(app): State<App>, h: HeaderMap) -> Response {
    if !env::var("OBSERVABILITY_METRICS_ENDPOINT_ENABLED").is_ok_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "1" | "on"
        )
    }) {
        return (StatusCode::NOT_FOUND,Json(json!({"error":{"message":"Not found","type":"invalid_request_error","code":"model_not_found"}}))).into_response();
    }
    if !authorized(&h) {
        return (StatusCode::UNAUTHORIZED,[(header::WWW_AUTHENTICATE,"Basic realm=\"OmniRoute metrics\", charset=\"UTF-8\"")],Json(json!({"error":{"message":"Unauthorized","type":"authentication_error","code":"invalid_api_key"}}))).into_response();
    }
    let since = (chrono::Utc::now()
        - chrono::Duration::from_std(app.server.as_ref().unwrap().started.elapsed())
            .unwrap_or_default())
    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    match app.store.run(move |db| render(db, &since)).await {
        Ok(text) => (
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            text,
        )
            .into_response(),
        Err(e) => internal(e),
    }
}
#[derive(Default)]
struct Sample {
    total: u64,
    free: u64,
    rss: u64,
    heap: u64,
    heap_capacity: u64,
    cpu: f64,
    process: f64,
}

#[cfg(target_os = "macos")]
fn sample() -> Sample {
    fn read(program: &str, args: &[&str]) -> String {
        std::process::Command::new(program)
            .args(args)
            .env_clear()
            .env("LC_ALL", "C")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }
    let total = read("/usr/sbin/sysctl", &["-n", "hw.memsize"])
        .trim()
        .parse()
        .unwrap_or_default();
    let vm = read("/usr/bin/vm_stat", &[]);
    let page = vm
        .lines()
        .next()
        .and_then(|s| s.split_whitespace().find_map(|n| n.parse::<u64>().ok()))
        .unwrap_or(4096);
    let free = vm
        .lines()
        .filter(|s| s.starts_with("Pages free:") || s.starts_with("Pages speculative:"))
        .filter_map(|s| {
            s.split_whitespace()
                .last()?
                .trim_end_matches('.')
                .parse::<u64>()
                .ok()
        })
        .sum::<u64>()
        * page;
    let mut stats = Sample {
        total,
        free,
        ..Default::default()
    };
    let id = std::process::id().to_string();
    for line in read("/bin/ps", &["-A", "-o", "pid=,%cpu=,rss="]).lines() {
        let mut it = line.split_whitespace();
        let p = it.next();
        let cpu = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.);
        stats.cpu += cpu;
        if p == Some(&id) {
            stats.process = cpu;
            stats.rss = it
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or_default()
                * 1024
        }
    }
    stats.cpu /= std::thread::available_parallelism().map_or(1, usize::from) as f64;
    #[repr(C)]
    #[derive(Default)]
    struct Allocator {
        blocks: u32,
        used: usize,
        max: usize,
        allocated: usize,
    }
    unsafe extern "C" {
        fn malloc_zone_statistics(zone: *mut std::ffi::c_void, out: *mut Allocator);
    }
    let mut allocator = Allocator::default();
    // Darwin accepts a null zone to aggregate the process's malloc zones.
    unsafe { malloc_zone_statistics(std::ptr::null_mut(), &mut allocator) };
    stats.heap = allocator.used as u64;
    stats.heap_capacity = allocator.allocated as u64;
    stats
}
#[cfg(target_os = "linux")]
fn sample() -> Sample {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let kb = |s: &str, k: &str| {
        s.lines()
            .find(|x| x.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    let mem = read("/proc/meminfo");
    let proc = read("/proc/self/status");
    let ticks = read("/proc/stat")
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|n| n.parse::<u64>().ok())
        .collect::<Vec<_>>();
    let total = ticks.iter().sum::<u64>();
    let idle =
        ticks.get(3).copied().unwrap_or_default() + ticks.get(4).copied().unwrap_or_default();
    let task = read("/proc/self/stat")
        .rsplit_once(") ")
        .map(|(_, s)| {
            s.split_whitespace()
                .skip(11)
                .take(2)
                .filter_map(|t| t.parse::<u64>().ok())
                .sum::<u64>()
        })
        .unwrap_or_default();
    static LAST: std::sync::Mutex<Option<(u64, u64, u64)>> = std::sync::Mutex::new(None);
    let (prev, rest, own) = LAST
        .lock()
        .unwrap()
        .replace((total, idle, task))
        .unwrap_or((total, idle, task));
    let delta = total.saturating_sub(prev);
    let pct = |n: u64| 100. * n as f64 / delta.max(1) as f64;
    Sample {
        total: kb(&mem, "MemTotal:"),
        free: kb(&mem, "MemFree:"),
        rss: kb(&proc, "VmRSS:"),
        heap: kb(&proc, "RssAnon:"),
        heap_capacity: kb(&proc, "VmData:"),
        cpu: pct(delta.saturating_sub(idle.saturating_sub(rest))),
        process: pct(task.saturating_sub(own))
            * std::thread::available_parallelism().map_or(1, usize::from) as f64,
    }
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sample() -> Sample {
    Sample::default()
}
pub(super) fn system(db: &Connection, i: &Input) -> Result<Response> {
    let sample = sample();
    let used = sample.total.saturating_sub(sample.free);
    let mut v = json!({"host":{"cpuPercent":sample.cpu.min(100.),"memory":{"totalBytes":sample.total,"usedBytes":used,"freeBytes":sample.free,"usedPercent":(1000.*used as f64/sample.total.max(1) as f64).round()/10.},"cpuCount":std::thread::available_parallelism().map_or(1,usize::from),"platform":if cfg!(target_os="macos"){"darwin"}else{env::consts::OS}},"process":{"cpuPercent":sample.process,"memory":{"rssBytes":sample.rss,"heapUsedBytes":sample.heap,"heapTotalBytes":sample.heap_capacity},"pid":std::process::id(),"uptimeSeconds":i.app.server.as_ref().unwrap().started.elapsed().as_secs()}});
    if i.query("keyUsageLimits") == "1" {
        let mut gauges = vec![];
        for k in rows(
            db,
            "SELECT id FROM api_keys WHERE is_active=1 AND usage_limit_enabled=1",
            [],
        )? {
            let id = k["id"].as_str().unwrap();
            let Some(key) = account::key_record(db, id)? else {
                continue;
            };
            let s = account::limits(db, id, &key)?;
            for window in ["daily", "weekly", "fiveHour"] {
                if let Some(n) = s[format!("{window}LimitUsd")].as_f64().filter(|n| *n > 0.) {
                    gauges.push(json!({"keyId":id,"window":window,"usedRatio":s[format!("{window}SpentUsd")].as_f64().map(|x|x/n)}))
                }
            }
        }
        v["keyUsageLimits"] = json!({"gauges":gauges,"refusals":[]});
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")],
        Json(v),
    )
        .into_response())
}

pub(crate) fn memory_usage() -> Value {
    let m = sample();
    json!({"rss":m.rss,"heapUsed":m.heap,"heapTotal":m.heap_capacity,"external":0,"arrayBuffers":0})
}
