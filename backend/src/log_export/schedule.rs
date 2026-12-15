use super::*;
use chrono::{DateTime, Datelike, Timelike};

fn cron() -> String {
    env::var("OMNIROUTE_LOG_EXPORT_CRON")
        .unwrap_or_default()
        .trim()
        .to_owned()
}
pub(crate) fn expression() -> String {
    let c = cron();
    if c.is_empty() {
        "0 * * * *".to_owned()
    } else {
        c
    }
}
pub(super) fn status(db: &Connection, value: &mut Value) -> Result<()> {
    let job = job_registry::lookup(db, "log_export")?;
    value["job"]=job.map(|job|json!({"id":"log_export","enabled":job["enabled"],"cron":job["cron"],"timezone":"UTC"})).unwrap_or_default();
    value["runs"] = job_registry::history(db, "log_export", 20)?;
    Ok(())
}
fn field(pattern: &str, n: u32, min: u32, max: u32) -> Option<bool> {
    let mut matched = false;
    for part in pattern.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<u32>().ok()?),
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((l, h)) = range.split_once('-') {
            (l.parse().ok()?, h.parse().ok()?)
        } else {
            let lo = range.parse().ok()?;
            (lo, if part.contains('/') { max } else { lo })
        };
        if step == 0 || lo < min || hi > max || lo > hi {
            return None;
        }
        let contains = |v: u32| (lo..=hi).contains(&v) && (v - lo).is_multiple_of(step);
        matched |= contains(n) || (max == 7 && n == 0 && contains(7));
    }
    Some(matched)
}
pub(crate) fn due(pattern: &str, at: DateTime<Utc>) -> Option<bool> {
    let parts = pattern.split_whitespace().collect::<Vec<_>>();
    let (second, minute, hour, day, month, weekday) = match parts.as_slice() {
        [m, h, d, mo, w] => ("0", *m, *h, *d, *mo, *w),
        [s, m, h, d, mo, w] => (*s, *m, *h, *d, *mo, *w),
        _ => return None,
    };
    let seconds = field(second, at.second(), 0, 59)?;
    let minutes = field(minute, at.minute(), 0, 59)?;
    let hours = field(hour, at.hour(), 0, 23)?;
    let days = field(day, at.day(), 1, 31)?;
    let months = field(month, at.month(), 1, 12)?;
    let weekdays = field(weekday, at.weekday().num_days_from_sunday(), 0, 7)?;
    let day_matches = if day == "*" || weekday == "*" {
        days && weekdays
    } else {
        days || weekdays
    };
    Some(seconds && minutes && hours && months && day_matches)
}

pub(crate) async fn run_all(app: &App) -> Result<(i64, Option<String>)> {
    let all = app.store.run(|db| read(db, None)).await?;
    let mut count = 0i64;
    let mut errors = vec![];
    for d in all.into_iter().filter(|d| d["enabled"] == true) {
        let name = d["name"].as_str().unwrap_or_default().to_owned();
        match runner::run(app, d, true).await {
            Ok(r) => {
                count += r["exported"].as_i64().unwrap_or_default();
                if r["success"] == false {
                    errors.push(format!(
                        "{name}: {}",
                        r["error"].as_str().unwrap_or("unknown error")
                    ))
                }
            }
            Err(_) => errors.push(format!("{name}: Export failed")),
        }
    }
    Ok((count, (!errors.is_empty()).then(|| errors.join("; "))))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utc_schedule() {
        let at = "2026-12-13T13:00:00Z".parse().unwrap();
        for (expr, expected) in [
            ("0 * * * *", Some(true)),
            ("*/10 0 * * * *", Some(true)),
            ("5 0 * * * *", Some(false)),
            ("*/5 8-20 1,13 12 7", Some(true)),
            ("*/5 8-20/2 * * *", Some(false)),
            ("*/0 * * * *", None),
            ("30 25 * * *", None),
        ] {
            assert_eq!(due(expr, at), expected);
        }
    }

    #[tokio::test]
    async fn scheduled_job_records_failures_and_only_drains_enabled_destinations() -> Result<()> {
        let data = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let server = bootstrap::init(&data, 0)?;
        let app = build_state(
            None,
            None,
            Some(data.join("storage.sqlite").to_string_lossy().into_owned()),
            Some(server.storage.clone()),
            Some(server),
        )?;
        app.store.run(|db|{
       db.execute_batch("INSERT INTO call_logs(id,timestamp,path) VALUES ('log','2026-11-05T00:00:00Z','/filtered');
         INSERT INTO log_export_destinations(id,name,type,config,enabled,created_at,updated_at)
         VALUES ('disabled','disabled','unknown','{}',0,'a','b'),
         ('bad','bad','unknown','{}',1,'a','b'),
         ('ok','ok','otlp-http',json_object('endpoint','http://127.0.0.1:1'),1,'a','b')")?;
       Ok(())
    }).await?;
        job_registry::execute(&app, "log_export").await?;
        app.store
            .run(|db| {
                let mut v = json!({});
                status(db, &mut v)?;
                let r = &v["runs"][0];
                assert_eq!(r["status"], "failure");
                assert_eq!(r["recordsAffected"], 1);
                assert!(r["errorMessage"].as_str().unwrap().starts_with("bad:"));
                assert!(read(db, Some("disabled"))?[0]["lastRunAt"].is_null());
                assert_eq!(read(db, Some("ok"))?[0]["cursorRowId"], 1);
                db.execute("DELETE FROM log_export_destinations WHERE id='bad'", [])?;
                Ok(())
            })
            .await?;
        for _ in 0..20 {
            job_registry::execute(&app, "log_export").await?;
        }
        app.store
            .run(|db| {
                let mut v = json!({});
                status(db, &mut v)?;
                assert_eq!(v["runs"].as_array().unwrap().len(), 20);
                assert_eq!(v["runs"][0]["status"], "success");
                assert_eq!(v["runs"][0]["recordsAffected"], 0);
                assert_eq!(v["runs"][0]["id"], 21);
                Ok(())
            })
            .await?;
        drop(app);
        std::fs::remove_dir_all(data)?;
        Ok(())
    }
}
