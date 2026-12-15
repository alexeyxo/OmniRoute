use super::*;
use chrono::{Days, Local, Months, TimeZone};

const KEY: &str = "vacuum.state";

fn mode(db: &Connection) -> Result<&'static str> {
    Ok(match number(db, "auto_vacuum")? {
        1 => "FULL",
        2 => "INCREMENTAL",
        _ => "NONE",
    })
}
pub(super) fn configure(db: &Connection, config: &Value) -> Result<()> {
    let target = &config["optimization"];
    let desired = target["autoVacuumMode"].as_str().unwrap_or("INCREMENTAL");
    let size = target["pageSize"].as_u64().unwrap_or(4096);
    ensure!(
        size.is_power_of_two() && (512..=65536).contains(&size),
        "Invalid page size"
    );
    if number(db, "page_size")? as u64 == size && mode(db)? == desired {
        return Ok(());
    }
    let pragma = match desired {
        "NONE" => 0,
        "FULL" => 1,
        "INCREMENTAL" => 2,
        _ => anyhow::bail!("Invalid auto_vacuum mode"),
    };
    let wal = db
        .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))?
        .eq_ignore_ascii_case("wal");
    if wal {
        db.execute_batch("PRAGMA journal_mode=DELETE;")?;
    }
    let result = (|| -> Result<()> {
        db.pragma_update(None, "auto_vacuum", pragma)?;
        db.pragma_update(None, "page_size", size)?;
        db.execute_batch("VACUUM;")?;
        ensure!(
            number(db, "page_size")? as u64 == size && mode(db)? == desired,
            "SQLite did not apply storage configuration"
        );
        Ok(())
    })();
    if wal {
        db.execute_batch("PRAGMA journal_mode=WAL;")?;
    }
    result
}
fn next_run(freq: &str, hour: u32, last: Option<i64>, now: i64) -> Option<i64> {
    if freq == "never" {
        return None;
    }
    let base = last.unwrap_or(now);
    let mut date = Local.timestamp_millis_opt(base).single()?.date_naive();
    loop {
        let at = date.and_hms_opt(hour, 0, 0)?;
        let candidate = Local
            .from_local_datetime(&at)
            .earliest()
            .or_else(|| {
                Local
                    .from_local_datetime(&(at + chrono::Duration::hours(1)))
                    .earliest()
            })?
            .timestamp_millis();
        if candidate > base && candidate > now {
            return Some(candidate);
        }
        date = match freq {
            _ if last.is_none() => date.checked_add_days(Days::new(1))?,
            "weekly" => date.checked_add_days(Days::new(7))?,
            "monthly" => date.checked_add_months(Months::new(1))?,
            _ => date.checked_add_days(Days::new(1))?,
        };
    }
}
fn interval(freq: &str) -> i64 {
    let days = match freq {
        "daily" => 1,
        "weekly" => 7,
        "monthly" => 30,
        _ => 0,
    };
    days * 86400000i64
}
fn schedule(v: &mut Value, config: &Value) {
    let options = &config["optimization"];
    let frequency = options["scheduledVacuum"].as_str().unwrap_or("never");
    let hour = options["vacuumHour"].as_u64().unwrap_or(2) as u32;
    v["enabled"] = json!(frequency != "never");
    v["intervalMs"] = json!(interval(frequency));
    v["nextRunAt"] = json!(next_run(
        frequency,
        hour,
        v["lastRunAt"].as_i64(),
        Utc::now().timestamp_millis()
    ));
}
pub(super) fn load(db: &Connection, config: &Value) -> Result<Value> {
    let mut state = dashboard::values(db, NS)?.remove(KEY).unwrap_or_else(|| {
        json!({
            "lastRunAt":null,"lastError":null,"lastDurationMs":null,"isRunning":false,
            "fullVacuumRequestedAt":null,"fullVacuumRequestReason":null,"lastReclaimedPages":null
        })
    });
    let live = mode(db)?;
    let desired = &config["optimization"]["autoVacuumMode"];
    state["autoVacuumDrift"] = if desired == live {
        Value::Null
    } else {
        json!({"configured":desired,"live":live})
    };
    if state.get("nextRunAt").is_none() {
        schedule(&mut state, config);
    }
    Ok(state)
}
pub(super) fn reschedule(db: &Connection, config: &Value) -> Result<()> {
    let mut v = load(db, config)?;
    schedule(&mut v, config);
    native::put(db, NS, KEY, &v)
}
pub(super) async fn state(State(app): State<App>) -> Response {
    let running = app.server.as_ref().unwrap().vacuum_lock.try_lock().is_err();
    app.store
        .run(move |db| {
            let mut state = load(db, &read(db)?)?;
            state["isRunning"] = json!(running);
            Ok(Json(json!({"state":state})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
fn compact(db: &Connection, config: &Value, state: &Value) -> Result<Option<i64>> {
    if !state["autoVacuumDrift"].is_null() {
        configure(db, config)?;
        return Ok(None);
    }
    if mode(db)? == "INCREMENTAL" {
        let before = number(db, "freelist_count")?;
        db.execute_batch("PRAGMA incremental_vacuum(2000);")?;
        Ok(Some((before - number(db, "freelist_count")?).max(0)))
    } else {
        db.execute_batch("VACUUM;")?;
        Ok(None)
    }
}
async fn run(app: &App, automatic: bool) -> Result<Response> {
    let lock = app.server.as_ref().unwrap().vacuum_lock.clone();
    let Ok(guard) = lock.try_lock_owned() else {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({"success":false,"error":"A vacuum is already in progress"})),
        )
            .into_response());
    };
    // Avoid draining all SQLite workers on each idle scheduler tick. The
    // exclusive operation below rechecks the schedule after taking the gate.
    if automatic
        && !app
            .store
            .run(|db| {
                let config = read(db)?;
                let state = load(db, &config)?;
                Ok(state["nextRunAt"]
                    .as_i64()
                    .is_some_and(|at| at <= Utc::now().timestamp_millis()))
            })
            .await?
    {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    app.store.exclusive(move|db|{
        let _guard=guard;
        let config=read(db)?;
        let mut state=load(db,&config)?;
        let now=Utc::now().timestamp_millis();
        if automatic && state["nextRunAt"].as_i64().is_none_or(|n|n>now){return Ok(StatusCode::NO_CONTENT.into_response());}
        let start=std::time::Instant::now();
        let result=compact(db,&config,&state);
        let duration=start.elapsed().as_millis() as u64;
        state["lastRunAt"]=json!(now);
        state["lastDurationMs"]=json!(duration);
        let response=match result{
            Ok(reclaimed)=>{
                state["lastReclaimedPages"]=json!(reclaimed);
                state["lastError"]=Value::Null;
                state["autoVacuumDrift"]=Value::Null;
                Json(json!({"success":true,"duration":duration,"message":format!("VACUUM completed in {duration}ms")})).into_response()
            }
            Err(e)=>{
                eprintln!("VACUUM failed: {e}");
                state["lastError"]=json!("VACUUM failed");
                (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"success":false,"error":"VACUUM failed","duration":duration}))).into_response()
            }
        };
        schedule(&mut state,&config);
        native::put(db,NS,KEY,&state)?;
        Ok(response)
    }).await
}
pub(super) async fn manual(State(app): State<App>) -> Response {
    run(&app, false).await.unwrap_or_else(internal)
}
pub(super) async fn tick(app: &App) -> Result<()> {
    run(app, true).await?;
    let dir = app.server.as_ref().unwrap().data.clone();
    app.store
        .run(move |db| {
            let config = read(db)?;
            let options = &config["backup"];
            let period = interval(options["autoBackupFrequency"].as_str().unwrap_or("never"));
            if options["autoBackupEnabled"] != true || period == 0 {
                return Ok(());
            }
            let now = Utc::now().timestamp_millis();
            let saved = dashboard::values(db, NS)?;
            if saved
                .get("backup.lastAt")
                .and_then(Value::as_i64)
                .is_none_or(|last| now.saturating_sub(last) >= period)
            {
                snapshot(
                    db,
                    &dir,
                    "automatic",
                    options["keepLastNBackups"].as_u64().unwrap_or(3) as usize,
                )?;
                native::put(db, NS, "backup.lastAt", &json!(now))?;
            }
            Ok(())
        })
        .await
}
