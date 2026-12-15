//! Opt-in aggregate measurements, local stderr only. Never record SQL, bound
//! parameters, paths, credentials or payloads.
use std::{cell::RefCell, collections::BTreeMap, sync::LazyLock, time::Instant};

pub(super) static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("OMNIROUTE_SQLITE_PROFILE").as_deref() == Ok("1"));
#[derive(Default)]
struct Sample {
    calls: u64,
    queued_us: u128,
    work_us: u128,
    peak_us: u128,
    errors: u64,
}
struct Window {
    since: Instant,
    samples: BTreeMap<&'static str, Sample>,
}
thread_local! {
    static WINDOW:RefCell<Window>=RefCell::new(Window{since:Instant::now(),samples:BTreeMap::new()});
}
pub(super) fn record(label: &'static str, queued: Instant, started: Instant, error: bool) {
    let elapsed = started.elapsed().as_micros();
    WINDOW.with_borrow_mut(|w| {
        let sample = w.samples.entry(label).or_default();
        sample.calls += 1;
        sample.queued_us += started.duration_since(queued).as_micros();
        sample.work_us += elapsed;
        sample.peak_us = sample.peak_us.max(elapsed);
        sample.errors += u64::from(error);
        if w.since.elapsed().as_secs() >= 2 {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("sqlite");
            for (key, s) in &w.samples {
                eprintln!(
                    "db-profile {name} {key} {} {} {} {} {}",
                    s.calls, s.queued_us, s.work_us, s.peak_us, s.errors
                );
            }
            w.samples.clear();
            w.since = Instant::now();
        }
    });
}

type Timing = Option<(&'static str, Instant)>;

pub(super) fn start<F>(op: &F) -> Timing {
    (*ENABLED).then(|| (std::any::type_name_of_val(op), Instant::now()))
}
pub(super) fn invoke<T>(
    timing: Timing,
    op: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let start = timing.map(|_| Instant::now());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(op))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Storage operation panicked")));
    if let (Some((label, queued)), Some(started)) = (timing, start) {
        record(label, queued, started, result.is_err());
    }
    result
}
pub(super) fn commit_start() -> Option<Instant> {
    (*ENABLED).then(Instant::now)
}
