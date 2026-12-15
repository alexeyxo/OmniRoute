use super::*;

pub(super) fn list(db: &Connection, id: &str) -> Result<Vec<Value>> {
    let mut list=rows(db,"SELECT id,pool_id,label,days,start_minute,end_minute,timezone,mode,reserves,budget_value,budget_unit,budget_window,priority,enabled
        FROM quota_schedules WHERE pool_id=? ORDER BY priority DESC,id",[id])?;
    for schedule in &mut list {
        schedule["days"] = json!(
            schedule["days"]
                .as_str()
                .unwrap_or_default()
                .split(',')
                .filter_map(|d| d.parse::<u8>().ok())
                .filter(|d| *d <= 6)
                .collect::<Vec<_>>()
        );
        schedule["reserves"] = array(&schedule["reserves"]);
        if schedule.get("timezone").is_none() {
            schedule["timezone"] = Value::Null
        }
    }
    Ok(list)
}
fn generation_id() -> String {
    let mut millis = Utc::now().timestamp_millis();
    let mut id = String::new();
    while millis > 0 {
        id.insert(0, char::from_digit((millis % 36) as u32, 36).unwrap());
        millis /= 36;
    }
    format!("sched-{id}-{}", &Uuid::new_v4().simple().to_string()[..8])
}
pub(super) fn handle(db: &Connection, r: &RequestData) -> Result<Response> {
    let id = &r.id;
    if pools::find(db, id)?.is_none() {
        return Ok(reject(404, "Pool not found"));
    }
    if r.method == Method::PUT {
        let body = match validate::body("SchedulesReplace", &r.body) {
            Ok(v) => v,
            Err(e) => return Ok(reject(400, &e)),
        };
        let schedules = body["schedules"].as_array().unwrap();
        db.execute("DELETE FROM quota_schedules WHERE pool_id=?", [id])?;
        for s in schedules {
            let key = s["id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(generation_id);
            let days = s["days"]
                .as_array()
                .unwrap()
                .iter()
                .map(Value::to_string)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(",");
            let reserves = (s["reserves"] != json!([])).then(|| s["reserves"].to_string());
            let inserted=db.execute("INSERT INTO quota_schedules(id,pool_id,label,days,start_minute,end_minute,timezone,mode,reserves,budget_value,budget_unit,budget_window,priority,enabled)
              VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO NOTHING",params![key,id,s["label"].as_str(),days,s["startMinute"].as_i64(),s["endMinute"].as_i64(),s["timezone"].as_str(),s["mode"].as_str(),reserves,s["budgetValue"].as_f64(),s["budgetUnit"].as_str(),s["budgetWindow"].as_str(),s["priority"].as_i64(),s["enabled"].as_bool()])?;
            if inserted == 0 {
                return Ok(reject(500, "UNIQUE constraint failed: quota_schedules.id"));
            }
        }
        r.audit(
            db,
            "quota.schedules.updated",
            id,
            json!({"count":schedules.len()}),
        )?;
    }
    Ok(ok(json!({"schedules":list(db,id)?})))
}

pub(super) enum Window {
    Closed(Option<i64>),
    Blackout(Value),
    Open(Value),
    None,
}
pub(super) fn active(db: &Connection, pool: &str, ts: i64) -> Result<Window> {
    use chrono::{Datelike, Timelike};
    let now = chrono::DateTime::from_timestamp_millis(ts).unwrap();
    let parts = |t: &chrono::NaiveDateTime| {
        (
            t.weekday().num_days_from_sunday() as i64,
            (t.hour() * 60 + t.minute()) as i64,
        )
    };
    let mut retry = None;
    let mut open = None;
    let mut restricted = false;
    for s in list(db, pool)?.into_iter().filter(|s| s["enabled"] == true) {
        let zone = s["timezone"].as_str().and_then(|name| {
            chrono_tz::TZ_VARIANTS
                .iter()
                .find(|tz| tz.name().eq_ignore_ascii_case(name))
        });
        let (day, minute) = match zone {
            Some(tz) => parts(&now.with_timezone(tz).naive_local()),
            None => parts(&now.with_timezone(&chrono::Local).naive_local()),
        };
        let days = s["days"].as_array().unwrap();
        let includes = |d: i64| days.contains(&json!(d.rem_euclid(7)));
        let start = s["startMinute"].as_i64().unwrap();
        let end = s["endMinute"].as_i64().unwrap();
        let matching = if end > start {
            includes(day) && minute >= start && minute < end
        } else {
            (minute >= start && includes(day)) || (minute < end && includes(day - 1))
        };
        if s["mode"] == "block" {
            if matching {
                return Ok(Window::Blackout(s["label"].clone()));
            }
            continue;
        }
        restricted = true;
        if matching && open.is_none() {
            open = Some(s);
            continue;
        }
        for offset in 0..=7 {
            let delta = offset * 1440 + start - minute;
            if delta > 0 && includes(day + offset) {
                retry = Some(retry.map_or(delta * 60, |n: i64| n.min(delta * 60)));
                break;
            }
        }
    }
    Ok(if let Some(s) = open {
        Window::Open(s)
    } else if restricted {
        Window::Closed(retry)
    } else {
        Window::None
    })
}
