//! Incoming observations only. Addresses never trigger DNS or HTTP requests.
use super::*;
use chrono::{SecondsFormat, Utc};
use std::net::IpAddr;
const FLAG: &str = "PROXY_OPERATOR_EGRESS_ENABLED";
fn cutoff() -> String {
    let hours = env::var("PROXY_OPERATOR_EGRESS_WINDOW_HOURS")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| (1.0..=168.0).contains(n))
        .unwrap_or(24.) as i64;
    (Utc::now() - chrono::Duration::hours(hours)).to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub(super) fn merge(db: &Connection, members: &mut [Value]) -> Result<()> {
    let enabled = flags::disabled_by_default(db, FLAG)?;
    let window = cutoff();
    for m in members {
        if !m["egressIp"].is_string() {
            for k in ["egressIp", "at", "source"] {
                m[k] = Value::Null
            }
            continue;
        }
        if enabled
            && let Some((address, time)) = db
                .query_row(
                    "SELECT address,observed_at FROM proxy_operator_egress WHERE host=lower(?) AND port=? AND observed_at>=? AND julianday(observed_at)>=julianday(?) AND unixepoch(observed_at)<=unixepoch()+300 ORDER BY observed_at DESC LIMIT 1",
                    params![
                        m["host"].as_str(),
                        m["port"].as_i64(),
                        window,
                        m["at"].as_str()
                    ],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
        {
            m["egressIp"] = json!(address);
            m["at"] = json!(time);
            m["source"] = json!("operator");
        }
    }
    Ok(())
}
fn literal(s: &str) -> Option<String> {
    match s.parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            if ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || s == "168.63.129.16"
            {
                None
            } else {
                Some(ip.to_string())
            }
        }
        IpAddr::V6(ip) => {
            if ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
                || ip.to_ipv4_mapped().is_some()
            {
                return None;
            }
            let [a, b, c, d, ..] = ip.segments();
            Some(format!("v6:{a:x}:{b:x}:{c:x}:{d:x}"))
        }
    }
}
fn problem(code: u16, msg: &str, details: Option<Value>) -> Result<Response> {
    let mut error = json!({"type":if code==404{"not_found"}else{"invalid_request"},"message":msg});
    if let Some(d) = details {
        error["details"] = d
    }
    status(
        code,
        json!({"error":error,"requestId":uuid::Uuid::new_v4()}),
    )
}
pub(super) async fn push(State(app): State<App>, body: Bytes) -> Response {
    app.store
        .run(move |db| {
            if !flags::disabled_by_default(db, FLAG)? {
                return problem(404, "Operator egress observations are disabled", None);
            }
            let Ok(v) = serde_json::from_slice::<Value>(&body) else {
                return problem(400, "Invalid JSON body", None);
            };
            let tx = db.unchecked_transaction()?;
            let response = apply(&tx, &v)?;
            if response.status().is_success() {
                tx.commit()?
            }
            Ok(response)
        })
        .await
        .unwrap_or_else(internal)
}
fn keys_only(v: &Value, keys: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|obj| obj.keys().all(|k| keys.contains(&k.as_str())))
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default().trim()
}
fn port(v: &Value) -> Option<u16> {
    v.as_u64()
        .and_then(|n| n.try_into().ok())
        .or_else(|| text(v).parse().ok())
        .filter(|n| *n > 0)
}
fn invalid(field: &str, msg: &str) -> Result<Response> {
    problem(
        400,
        "Invalid request",
        Some(json!([{"field":field,"message":msg}])),
    )
}
fn apply(db: &Connection, v: &Value) -> Result<Response> {
    if !keys_only(v, &["version", "members", "refusals"]) || v["version"] != 1 {
        return invalid("version", "Invalid input: expected 1");
    }
    let Some(members) = v["members"].as_array() else {
        return invalid(
            "members",
            "Invalid input: expected array, received undefined",
        );
    };
    if members.is_empty() {
        return invalid("members", "Too small: expected array to have >=1 items");
    }
    if members.len() > 100 {
        return invalid("members", "Too big: expected array to have <=100 items");
    }
    let signals = match v.get("refusals") {
        None => &[][..],
        Some(Value::Array(a)) if a.len() <= 100 => a.as_slice(),
        _ => return invalid("refusals", "Invalid array"),
    };
    let now = Utc::now();
    let mut accepted = vec![];
    let mut rejected = vec![];
    let mut ignored = 0;
    let mut refusals = vec![];
    for (is_signal, rows) in [(false, members.as_slice()), (true, signals)] {
        for (idx, r) in rows.iter().enumerate() {
            let field = format!("{}.{idx}", if is_signal { "refusals" } else { "members" });
            let host = text(&r["host"]);
            let Some(port) = port(&r["port"]) else {
                return invalid(&format!("{field}.port"), "Invalid port");
            };
            if host.is_empty() {
                return invalid(&format!("{field}.host"), "Invalid host");
            }
            let at = text(&r["observedAt"]);
            let Some(date) = chrono::DateTime::parse_from_rfc3339(at)
                .ok()
                .filter(|_| at.ends_with('Z'))
            else {
                return invalid(&format!("{field}.observedAt"), "Invalid ISO datetime");
            };
            let age = now.timestamp_millis() - date.timestamp_millis();
            let member = format!("{host}:{port}");
            let routable = literal(host).is_some();
            let known = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM proxy_registry WHERE host=lower(?) AND port=?)",
                params![host, port],
                |row| row.get::<_, bool>(0),
            )?;
            if is_signal {
                if r["reason"] != "operator_reported" {
                    return invalid(
                        &format!("{field}.reason"),
                        "Invalid input: expected \"operator_reported\"",
                    );
                }
                if !keys_only(
                    r,
                    &["entry", "host", "port", "observedAt", "reason", "recovered"],
                ) || r.get("recovered").is_some_and(|v| !v.is_boolean())
                    || (!r["entry"].is_object() && text(&r["entry"]).is_empty())
                {
                    return invalid(&field, "Invalid refusal");
                }
                if routable
                    && known
                    && age.abs() <= 300000
                    && flags::enabled(db, "PROXY_SKIP_RECENTLY_FAILED", true)?
                {
                    let entry = &r["entry"];
                    if entry["host"].is_string()
                        || url::Url::parse(text(entry)).is_ok_and(|u| {
                            u.host().is_some()
                                && matches!(
                                    u.scheme(),
                                    "http" | "https" | "socks4" | "socks5" | "socks5h"
                                )
                        })
                    {
                        refusals.push((
                            keys::secret::fingerprint(&entry.to_string()),
                            r["recovered"] == true,
                        ));
                    }
                }
                continue;
            }
            if !keys_only(r, &["host", "port", "addresses", "observedAt"]) {
                return invalid(&field, "Invalid member");
            }
            let Some(addresses) = r["addresses"]
                .as_array()
                .filter(|a| (1..=10).contains(&a.len()) && a.iter().all(|s| !text(s).is_empty()))
            else {
                return invalid(&format!("{field}.addresses"), "Invalid addresses");
            };
            if !routable || age < -300000 {
                rejected.push(json!({"member":member,"reason":if routable{"future-observed-at"}else{"unroutable-host"}}));
                continue;
            }
            for a in addresses {
                if let Some(address) = literal(text(a)) {
                    accepted.push((host.to_lowercase(), port, address, at));
                    if !known {
                        ignored += 1
                    }
                } else {
                    rejected.push(
                        json!({"member":member,"address":text(a),"reason":"unroutable-address"}),
                    )
                }
            }
        }
    }
    if accepted.is_empty()
        && let Some(first) = rejected.first()
    {
        let label = format!(
            "{}{}: {}",
            text(&first["member"]),
            first["address"]
                .as_str()
                .map(|a| format!(" {a}"))
                .unwrap_or_default(),
            text(&first["reason"])
        );
        return problem(400, &label, Some(json!(rejected)));
    }
    for (host, port, address, at) in &accepted {
        db.execute("INSERT INTO proxy_operator_egress(host,port,address,observed_at) VALUES(?,?,?,?) ON CONFLICT(host,port,address) DO UPDATE SET observed_at=max(observed_at,excluded.observed_at)", params![host, port, address, at])?;
    }
    if !accepted.is_empty() {
        db.execute(
            "DELETE FROM proxy_operator_egress WHERE observed_at<?",
            [cutoff()],
        )?;
        for sub in [
            "SELECT rowid FROM (SELECT rowid,row_number() OVER(PARTITION BY host,port ORDER BY observed_at DESC,rowid DESC) AS n FROM proxy_operator_egress) WHERE n>10",
            "SELECT rowid FROM proxy_operator_egress ORDER BY observed_at DESC,rowid DESC LIMIT -1 OFFSET 2000",
        ] {
            let sql = format!(
                "DELETE FROM proxy_operator_egress WHERE rowid IN ({sub}) RETURNING host||':'||port,address"
            );
            let mut stmt = db.prepare(&sql)?;
            for row in stmt.query_map([],|r|Ok(json!({"member":r.get::<_,String>(0)?,"address":r.get::<_,String>(1)?,"reason":"cap-evicted"})))?{rejected.push(row?)}
        }
    }
    if !refusals.is_empty() {
        db.execute_batch("CREATE TEMP TABLE IF NOT EXISTS operator_refusals(entry TEXT PRIMARY KEY,at INTEGER);DELETE FROM operator_refusals WHERE at<unixepoch()-300;")?;
        for (key, recovered) in &refusals {
            db.execute(
                if *recovered {
                    "DELETE FROM operator_refusals WHERE entry=?"
                } else {
                    "INSERT OR REPLACE INTO operator_refusals VALUES(?,unixepoch())"
                },
                [key],
            )?;
        }
    }
    ok(
        json!({"version":1,"stored":accepted.len(),"ignored":ignored,"rejected":rejected,"refusalsStored":refusals.len(),"refusalsIgnored":signals.len()-refusals.len()}),
    )
}
