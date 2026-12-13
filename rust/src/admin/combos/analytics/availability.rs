use super::*;

pub(super) struct Inventory {
    pub(super) accounts: Vec<Value>,
    synced: BTreeMap<String, Value>,
    breakers: Vec<Value>,
}

fn variants(model: &str) -> [&str; 3] {
    let base = model.strip_suffix("[1m]").unwrap_or(model);
    [model, base, base.rsplit('/').next().unwrap_or(base)]
}

fn excluded(model: &str, data: &Value) -> bool {
    let patterns = data
        .get("excludedModels")
        .filter(|v| !v.is_null())
        .unwrap_or(&data["excluded_models"]);
    let matches = |pattern: &str| {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern == "**" {
            return false;
        }
        let expr = regex::escape(pattern)
            .replace(r"\*", ".*")
            .replace(r"\?", ".");
        regex::Regex::new(&format!("(?i)^{expr}$"))
            .is_ok_and(|re| variants(model).iter().any(|m| re.is_match(m)))
    };
    if let Some(csv) = patterns.as_str() {
        csv.split(',').any(matches)
    } else {
        items(patterns).iter().any(|v| matches(strval(v)))
    }
}

fn scope_cooldown<'a>(c: &'a Value, model: &str, now: i64) -> Option<(&'static str, &'a str, i64)> {
    if c["provider"] != "codex" {
        return None;
    }
    let name = model.to_ascii_lowercase();
    let scope = if name.contains("spark") || name.contains("bengalfox") {
        "spark"
    } else {
        "codex"
    };
    let until = c["providerSpecificData"]["codexScopeRateLimitedUntil"][scope].as_str()?;
    let delay = DateTime::parse_from_rfc3339(until).ok()?.timestamp_millis() - now;
    (delay > 0).then_some((scope, until, delay))
}

fn reason(c: &Value, model: &str, pin: &Value, allowed: &Value, now: i64, lock: &Value) -> Value {
    let id = strval(&c["id"]);
    let mut reason = json!({"scope":"connection","connectionId":id});
    let status = strval(&c["testStatus"]).trim().to_lowercase();
    let mut evidence = json!({"lastErrorType":c["lastErrorType"],"errorCode":c["errorCode"]});
    let until = strval(&c["rateLimitedUntil"]);
    let delay = DateTime::parse_from_rfc3339(until)
        .map(|t| t.timestamp_millis() - now)
        .unwrap_or(0);
    let (code, message) = if allowed.is_array() && !items(allowed).contains(&c["id"]) {
        (
            "connection_not_allowed",
            format!(
                "Connection {id} is not part of the inspected target's allowed connection set."
            ),
        )
    } else if pin.is_string() && pin != id {
        (
            "connection_not_allowed",
            format!("Connection {id} is not the connection pinned by this combo target."),
        )
    } else if excluded(model, &c["providerSpecificData"]) {
        reason["scope"] = json!("model");
        (
            "model_excluded",
            format!("Model {model} is excluded by this connection's model rules."),
        )
    } else if delay > 0 {
        reason["retryAfterMs"] = json!(delay);
        evidence["rateLimitedUntil"] = json!(until);
        evidence["backoffLevel"] = c["backoffLevel"].clone();
        reason["evidence"] = evidence;
        (
            "connection_cooldown",
            format!("Connection {id} is in cooldown until {until}."),
        )
    } else if matches!(status.as_str(), "credits_exhausted" | "banned" | "expired") {
        evidence["testStatus"] = json!(status);
        reason["evidence"] = evidence;
        (
            "connection_terminal_status",
            format!("Connection {id} is skipped because it has terminal status {status}."),
        )
    } else if status == "unavailable" {
        evidence["testStatus"] = json!(status);
        evidence["backoffLevel"] = c["backoffLevel"].clone();
        reason["evidence"] = evidence;
        (
            "connection_unavailable",
            format!("Connection {id} is marked unavailable and may be degraded for this target."),
        )
    } else if let Some((scope, until, delay)) = scope_cooldown(c, model, now) {
        reason["scope"] = json!("model");
        reason["retryAfterMs"] = json!(delay);
        reason["evidence"] = json!({"rateLimitedUntil":until,"scope":scope});
        (
            "codex_scope_cooldown",
            format!("Codex scope for {model} is in cooldown until {until}."),
        )
    } else if !lock.is_null() {
        reason["scope"] = json!("model");
        reason["retryAfterMs"] = lock["remainingMs"].clone();
        reason["evidence"] = json!({"reason":lock["reason"],"lockedAt":lock["lockedAt"],"failureCount":lock["failureCount"]});
        (
            "model_lockout",
            format!("Model {model} is locked out on connection {id}."),
        )
    } else {
        return Value::Null;
    };
    reason["code"] = json!(code);
    reason["message"] = json!(message);
    reason
}

fn lock<'a>(s: &'a Snapshot, c: &Value, model: &str) -> &'a Value {
    items(&s.locks["items"])
        .iter()
        .find(|l| {
            l["provider"] == c["provider"]
                && l["connectionId"] == c["id"]
                && strval(&l["model"]).eq_ignore_ascii_case(model)
        })
        .unwrap_or(&Value::Null)
}
// A single undecodable row makes the provider inventory unknown. Do not
// exclude a host on the basis of an incomplete list of advertised models.
fn read_inventory(db: &Connection) -> Result<BTreeMap<String, Value>> {
    let mut data = BTreeMap::new();
    let mut malformed = HashSet::new();
    let mut stmt=db.prepare("SELECT key,value FROM key_value WHERE namespace='syncedAvailableModels' AND value IS NOT NULL")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let Some((p, _)) = key.split_once(':') else {
            continue;
        };
        if !items(&builder::CATALOG["selfHosted"])
            .iter()
            .any(|id| id == p)
        {
            continue;
        }
        match serde_json::from_str(row.get_ref(1)?.as_str().unwrap_or_default()) {
            Ok(list) => {
                data.insert(key, list);
            }
            Err(_) => {
                malformed.insert(p.to_owned());
            }
        }
    }
    if !malformed.is_empty() {
        data.retain(|k, _| {
            k.split_once(':')
                .is_some_and(|(p, _)| !malformed.contains(p))
        })
    }
    Ok(data)
}

impl Inventory {
    pub(super) fn load(s: &Snapshot) -> Result<Self> {
        Ok(Self {
            accounts: native::rows(
                s.db,
                "SELECT id,provider,test_status,last_error_type,error_code,backoff_level,rate_limited_until,provider_specific_data,auth_type FROM provider_connections WHERE is_active=1 ORDER BY priority,updated_at DESC",
                [],
            )?,
            synced: read_inventory(s.db)?,
            breakers: native::rows(
                s.db,
                "SELECT name,state,failure_count,last_failure_time,options FROM domain_circuit_breakers",
                [],
            )?,
        })
    }
    pub(super) fn eligible(&self, s: &Snapshot, step: &Value, p: &str) -> Vec<String> {
        let model = strval(&step["model"]);
        let local = items(&builder::CATALOG["selfHosted"])
            .iter()
            .any(|v| v == p);
        self.accounts
            .iter()
            .filter(|c| c["provider"] == p)
            .filter_map(|c| {
                let id = c["id"].as_str()?;
                if !reason(
                    c,
                    model,
                    &step["connectionId"],
                    &step["allowedConnectionIds"],
                    s.now.timestamp_millis(),
                    lock(s, c, model),
                )
                .is_null()
                {
                    return None;
                }
                if local && let Some(list) = self.synced.get(&format!("{p}:{id}")) {
                    let ids: Vec<_> = items(list)
                        .iter()
                        .filter_map(|m| m["id"].as_str().filter(|v| !v.is_empty()))
                        .collect();
                    if !ids.is_empty() && !variants(model).iter().any(|v| ids.contains(v)) {
                        return None;
                    }
                }
                Some(id.to_owned())
            })
            .collect()
    }
    pub(super) fn inspect(&self, s: &Snapshot, target: &Value) -> Value {
        let p = strval(&target["provider"]);
        let model = strval(&target["model"]);
        let now = s.now.timestamp_millis();
        let b = self
            .breakers
            .iter()
            .find(|b| b["name"] == p)
            .unwrap_or(&Value::Null);
        let last = &b["lastFailureTime"];
        let failures = num(&b["failureCount"]);
        let options: Value = serde_json::from_str(strval(&b["options"])).unwrap_or_default();
        let cycles = num(&options["openCycleCount"]).clamp(3., 7.) as u32 - 3;
        let remaining = ((30000_i64 << cycles) - (now - last.as_i64().unwrap_or(0))).max(0);
        let (state, cb, retry) = match strval(&b["state"]) {
            "OPEN" if remaining > 0 => ("skipped", "OPEN", remaining),
            "OPEN" | "HALF_OPEN" => ("degraded", "HALF_OPEN", 0),
            _ => ("eligible", "CLOSED", 0),
        };
        let mut reasons = vec![];
        let mut summary = vec![];
        let mut accounts = vec![];
        let mut models = vec![];
        if cb != "CLOSED" {
            let (code, message) = if cb == "OPEN" {
                (
                    "provider_circuit_open",
                    format!("Provider {p} is skipped because its circuit breaker is OPEN."),
                )
            } else {
                (
                    "provider_circuit_half_open",
                    format!(
                        "Provider {p} is in HALF_OPEN probe mode; routing may limit traffic until recovery is confirmed."
                    ),
                )
            };
            reasons.push(json!({
                "scope": "provider",
                "code": code,
                "message": message,
                "retryAfterMs": retry,
                "evidence": {"circuitBreakerState":cb,"failureCount":failures,"lastFailureTime":last}
            }));
            summary.push(format!(
                "Provider circuit breaker is {}.",
                cb.to_lowercase()
            ));
        }
        let mut skipped = 0;
        let mut degraded = state == "degraded";
        for c in self.accounts.iter().filter(|c| c["provider"] == p) {
            let l = lock(s, c, model);
            let r = reason(c, model, &target["connectionId"], &Value::Null, now, l);
            let status = match r["code"].as_str() {
                None => "eligible",
                Some("connection_unavailable") => {
                    degraded = true;
                    "degraded"
                }
                _ => {
                    skipped += 1;
                    "skipped"
                }
            };
            let text = |key: &str| c[key].as_str().map(str::trim).filter(|v| !v.is_empty());
            accounts.push(json!({
                "connectionId": c["id"],
                "state": status,
                "reasonCode": r["code"],
                "retryAfterMs": r["retryAfterMs"],
                "testStatus": text("testStatus"),
                "lastErrorType": text("lastErrorType"),
                "errorCode": c["errorCode"],
                "backoffLevel": c["backoffLevel"]
            }));
            if !l.is_null() && r["code"] != "connection_not_allowed" {
                models.push(json!({
                    "provider": p,
                    "model": model,
                    "connectionId": c["id"],
                    "state": "skipped",
                    "reason": l["reason"],
                    "retryAfterMs": l["remainingMs"],
                    "lockedAt": l["lockedAt"],
                    "failureCount": l["failureCount"]
                }))
            }
            if !r.is_null() {
                reasons.push(r)
            }
        }
        if accounts.is_empty() {
            reasons.push(json!({
                "scope": "connection",
                "code": "no_active_connection",
                "message": format!("No active provider connection is configured for {p}.")
            }))
        }
        if skipped > 0 {
            summary.push(format!(
                "{skipped}/{} inspected account(s) skipped.",
                accounts.len()
            ))
        }
        if !models.is_empty() {
            summary.push(format!(
                "{} active model lockout(s) affect this target.",
                models.len()
            ))
        }
        if reasons.is_empty() {
            summary.push(
                "No active resilience block was found for this target at inspection time.".into(),
            )
        }
        let target_state = if state == "skipped" || skipped == accounts.len() {
            "skipped"
        } else if degraded {
            "degraded"
        } else {
            "eligible"
        };
        json!({
            "provider": {
                "provider": p,
                "state": state,
                "circuitBreakerState": cb,
                "retryAfterMs": retry,
                "failureCount": failures,
                "lastFailureTime": last
            },
            "accounts": accounts,
            "models": models,
            "skipReasons": reasons,
            "targetState": target_state,
            "summary": summary
        })
    }
}
