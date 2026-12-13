use super::*;
use std::sync::{Arc, Mutex};

const FRESH: i64 = 30_000;
const MAX_AGE: i64 = FRESH + 60_000;

// Only the four validated ranges are admitted. The DB worker serializes
// reads, background refreshes and invalidation after restoring a backup.
#[derive(Default)]
pub(crate) struct History(Mutex<BTreeMap<i64, Arc<Snapshot>>>);
pub(super) struct Snapshot {
    at: i64,
    pub(super) cutoff: String,
    pub(super) logs: Vec<Value>,
}
impl History {
    pub(crate) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    fn load(&self, db: &Connection, hours: i64, now: i64) -> Result<Arc<Snapshot>> {
        let cutoff = iso(now - hours * 3_600_000);
        let logs = rows(db, include_str!("../matrix.sql"), [&cutoff])?;
        let snapshot = Arc::new(Snapshot {
            at: now,
            cutoff,
            logs,
        });
        self.0.lock().unwrap().insert(hours, snapshot.clone());
        Ok(snapshot)
    }

    pub(super) fn get(
        &self,
        db: &Connection,
        hours: i64,
        now: i64,
    ) -> Result<(Arc<Snapshot>, bool)> {
        if let Some(s) = self.0.lock().unwrap().get(&hours).cloned()
            && (0..MAX_AGE).contains(&(now - s.at))
        {
            return Ok((s.clone(), now - s.at >= FRESH));
        }
        Ok((self.load(db, hours, now)?, false))
    }

    pub(super) fn refresh(&self, db: &Connection, hours: i64) -> Result<()> {
        // Another queued refresh or a restore may have won the race.
        let now = Utc::now().timestamp_millis();
        if self
            .0
            .lock()
            .unwrap()
            .get(&hours)
            .is_some_and(|s| now - s.at >= FRESH)
        {
            self.load(db, hours, now)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_history_can_be_stale_and_never_beyond_ninety_seconds() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE call_logs(id,provider,connection_id,model,requested_model,status,duration,timestamp,request_type,error)")?;
        let cache = History::default();
        let now = Utc::now().timestamp_millis();
        let (first, stale) = cache.get(&db, 1, now - 90_000)?;
        assert!(!stale);
        for (age, expected) in [(29_999, false), (30_000, true), (89_999, true)] {
            let (s, stale) = cache.get(&db, 1, first.at + age)?;
            assert_eq!(stale, expected);
            assert!(Arc::ptr_eq(&first, &s));
        }
        assert!(!Arc::ptr_eq(&first, &cache.get(&db, 1, now)?.0));
        let old = cache.get(&db, 24, now - 50_000)?.0;
        cache.refresh(&db, 24)?;
        let new = cache.get(&db, 24, now)?.0;
        assert!(!Arc::ptr_eq(&old, &new));
        cache.clear();
        cache.refresh(&db, 24)?;
        assert!(cache.0.lock().unwrap().is_empty());
        Ok(())
    }
}
