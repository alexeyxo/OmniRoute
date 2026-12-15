use super::*;
use std::{collections::HashMap, sync::Mutex, time::Instant};

const WINDOW: Duration = Duration::from_secs(900);
const MAX: usize = 5;
#[derive(Default)]
struct Bucket {
    first: Option<Instant>,
    failures: usize,
    until: Option<Instant>,
    active: usize,
}

#[derive(Clone, Default)]
pub(crate) struct Attempts(Arc<Mutex<HashMap<Option<IpAddr>, Bucket>>>);

pub(super) struct Attempt {
    slots: Option<Attempts>,
    peer: Option<IpAddr>,
}
impl Attempts {
    pub(super) fn start(&self, peer: Option<IpAddr>, enabled: bool) -> Result<Attempt, u64> {
        if !enabled {
            return Ok(Attempt { slots: None, peer });
        }
        let mut map = self.0.lock().unwrap();
        let now = Instant::now();
        map.retain(|_, entry| {
            entry.active > 0
                || entry.until.is_some_and(|v| v > now)
                || entry.first.is_some_and(|t| t.elapsed() <= WINDOW)
        });
        let b = map.entry(peer).or_default();
        if let Some(until) = b.until.filter(|v| *v > now) {
            return Err((until - now).as_secs_f64().ceil() as u64);
        }
        if b.first.is_some_and(|t| t.elapsed() > WINDOW) {
            b.first = None;
            b.failures = 0;
        }
        if b.failures + b.active >= MAX {
            return Err(WINDOW.as_secs());
        }
        b.active += 1;
        Ok(Attempt {
            slots: Some(self.clone()),
            peer,
        })
    }
}
impl Attempt {
    pub(super) fn failure(&self) -> bool {
        let Some(slots) = &self.slots else {
            return false;
        };
        let mut map = slots.0.lock().unwrap();
        let b = map.entry(self.peer).or_default();
        b.first.get_or_insert_with(Instant::now);
        b.failures += 1;
        if b.failures >= MAX {
            b.until = Some(Instant::now() + WINDOW);
            true
        } else {
            false
        }
    }
    pub(super) fn success(&self) {
        if let Some(slots) = &self.slots {
            let mut map = slots.0.lock().unwrap();
            let b = map.entry(self.peer).or_default();
            b.first = None;
            b.until = None;
            b.failures = 0;
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(slots) = &self.slots {
            let mut map = slots.0.lock().unwrap();
            let b = map.get_mut(&self.peer).unwrap();
            b.active -= 1;
            if b.active == 0 && b.failures == 0 {
                map.remove(&self.peer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reserves_slots_until_request_finishes() {
        let state = Attempts::default();
        let group: Vec<_> = (0..MAX).map(|_| state.start(None, true).unwrap()).collect();
        assert!(state.start(None, true).is_err());
        assert!(state.start(None, false).is_ok());
        group[0].success();
        assert!(state.start(None, true).is_err());
        drop(group);
        for i in 1..=MAX {
            assert_eq!(state.start(None, true).unwrap().failure(), i == MAX)
        }
        assert!(state.start(None, true).is_err());
        assert!(state.start(Some("::1".parse().unwrap()), true).is_ok());
    }
}
