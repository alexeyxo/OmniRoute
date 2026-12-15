// Resolve account order only after key restrictions are applied. A different
// model in the same combo must not consume another turn until it is tried.
use super::*;
use rand::seq::SliceRandom;
use routing::Target;
use rusqlite::{Connection, params};
use std::collections::HashMap;

#[derive(Default)]
struct StateRow {
    used: i64,
    count: u64,
    failed: bool,
}

fn choose(
    db: &Connection,
    ids: &[String],
    mode: &str,
    limit: u64,
    retry: bool,
) -> Result<Vec<String>> {
    let tx = db.unchecked_transaction()?;
    let mut info = HashMap::new();
    {
        let mut stmt=tx.prepare("SELECT coalesce(CAST(unixepoch(last_used_at,'subsec')*1000 AS INTEGER),0), max(coalesce(consecutive_use_count,0),0),length(coalesce(last_error,''))>0 OR EXISTS(SELECT 1 FROM domain_circuit_breakers WHERE name=?1 AND failure_count>0) FROM provider_connections WHERE id=?1")?;
        for id in ids {
            let row = stmt.query_row([id], |r| {
                Ok(StateRow {
                    used: r.get(0)?,
                    count: r.get(1)?,
                    failed: r.get(2)?,
                })
            })?;
            info.insert(id.clone(), row);
        }
    }
    let mut order = ids.to_owned();
    let mut count = 1;
    order.sort_by_key(|id| info[id].used);
    let current = order.last().unwrap();
    let latest = info[current].used;
    match mode {
        "round-robin" if !retry && latest > 0 && info[current].count < limit => {
            count = info[current].count + 1;
            order.rotate_right(1);
        }
        "p2c" => {
            order.shuffle(&mut rand::rng());
            let score = |i: usize| {
                info[&order[i]]
                    .count
                    .saturating_add(if info[&order[i]].failed { 10 } else { 0 })
            };
            if score(1) < score(0) {
                order.swap(0, 1)
            }
            if latest > 0 && info[&order[0]].used == latest {
                count = info[&order[0]].count.saturating_add(1)
            }
        }
        _ => {}
    }
    tx.execute("UPDATE provider_connections SET last_used_at=strftime('%Y-%m-%dT%H:%M:%fZ',max(unixepoch('subsec'),(?1+1)/1000.0),'unixepoch'),consecutive_use_count=?2 WHERE id=?3",params![latest,count,order[0]])?;
    tx.commit()?;
    Ok(order)
}

pub async fn order(app: &App, s: &Snapshot, group: &mut [Target], retry: bool) -> Result<()> {
    let mode = s
        .settings
        .get("fallbackStrategy")
        .and_then(Value::as_str)
        .unwrap_or("fill-first");
    if group.len() < 2 || matches!(mode, "fill-first" | "cost-optimized") {
        return Ok(());
    }
    let provider = |t: &Target| &s.routes.providers[t.index];
    let ids: Vec<_> = group
        .iter()
        .filter_map(|t| provider(t).connection.clone())
        .collect();
    if ids.len() != group.len() {
        return Ok(());
    }
    match mode {
        "random" => group.shuffle(&mut rand::rng()),
        "strict-random" => {
            let mut counters = app.counters.lock().await;
            let pick = counters.draw(&format!("account:{}", provider(&group[0]).id), &ids);
            group.swap(0, pick)
        }
        "least-used" | "round-robin" | "p2c" => {
            let limit = s
                .settings
                .get("stickyRoundRobinLimit")
                .and_then(Value::as_u64)
                .unwrap_or(3);
            let mode = mode.to_owned();
            let order = app
                .store
                .run(move |db| choose(db, &ids, &mode, limit, retry))
                .await?;
            group.sort_by_key(|t| {
                order
                    .iter()
                    .position(|id| provider(t).connection.as_ref() == Some(id))
            })
        }
        _ => {}
    }
    Ok(())
}

#[test]
fn sticky_rotation_and_health() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE provider_connections(id TEXT PRIMARY KEY,last_used_at TEXT,consecutive_use_count INTEGER,last_error TEXT);
    CREATE TABLE domain_circuit_breakers(name TEXT,failure_count INTEGER);
    INSERT INTO provider_connections(id) VALUES('a'),('b');")?;
    let ids = ["a".to_owned(), "b".to_owned()];
    for expected in ["a", "a", "b", "b", "a"] {
        assert_eq!(choose(&db, &ids, "round-robin", 2, false)?[0], expected)
    }
    assert_eq!(choose(&db, &ids, "round-robin", 3, true)?[0], "b");
    assert_eq!(choose(&db, &ids, "least-used", 1, false)?[0], "a");
    db.execute(
        "UPDATE provider_connections SET last_error='failed' WHERE id='b'",
        [],
    )?;
    assert_eq!(choose(&db, &ids, "p2c", 1, false)?[0], "a");
    Ok(())
}
