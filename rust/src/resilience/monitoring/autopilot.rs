use super::*;
use axum::{body::Bytes, http::HeaderMap};
use sha2::{Digest, Sha256};

mod actions;
pub(crate) use actions::apply;

fn fingerprint(input: &Value) -> String {
    // serde_json's default sorted object keys match stableStringify for this schema.
    hex::encode(&Sha256::digest(input.to_string().as_bytes())[..8])
}
fn stale(row: &Value, now: i64) -> bool {
    !terminal(row)
        && remaining(row, now) == 0
        && (["lastError", "lastErrorType", "errorCode"]
            .iter()
            .any(|k| text(&row[*k]).is_some())
            || millis(&row["rateLimitedUntil"]).is_some_and(|t| t != 0 && t <= now)
            || text(&row["testStatus"]).is_some_and(|s| {
                matches!(s.to_ascii_lowercase().as_str(), "unavailable" | "error")
            }))
}
struct Issue<'a> {
    kind: &'a str,
    severity: &'a str,
    title: String,
    recommendation: &'a str,
    actions: &'a [(&'a str, &'a str, &'a str)],
}
impl Issue<'_> {
    fn view(self, target: &Value, evidence: &Value, include: bool) -> Value {
        let mut id = format!("pha_{}", self.kind);
        for key in ["provider", "connectionId", "model"] {
            if let Some(v) = text(&target[key]) {
                id.push('_');
                id.push_str(v);
            }
        }
        let id: String = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "_.:-".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let mut stable = evidence.clone();
        if let Some(map) = stable.as_object_mut() {
            map.remove("remainingMs");
            map.remove("retryAfterMs");
        }
        let actions:Vec<_>=self.actions.iter().filter(|_|include).map(|(kind,label,risk)|{
            let hash=fingerprint(&json!({"type":kind,"target":target,"evidence":stable}));
            json!({"type":kind,"label":label,"risk":risk,"target":target,"requiresConfirmation":true,"preconditionsHash":hash})
        }).collect();
        json!({"id":id,"kind":self.kind,"severity":self.severity,"title":self.title,"recommendation":self.recommendation,
            "evidence":evidence,"target":target,"actions":actions})
    }
}
fn connection_issues(row: &Value, now: i64, include: bool, out: &mut Vec<Value>) {
    let Some(id) = text(&row["id"]) else {
        return;
    };
    let label = label(row);
    let target = json!({"connectionId":id,"provider":text(&row["provider"])});
    let evidence = json!({"connectionId":id,"label":label,"testStatus":row["testStatus"],
        "lastErrorType":row["lastErrorType"],"lastErrorAt":row["lastErrorAt"],
        "lastErrorHash":text(&row["lastError"]).map(|e|fingerprint(&json!(e))),
        "errorCode":row["errorCode"],"backoffLevel":row["backoffLevel"],"updatedAt":row["updatedAt"],
        "rateLimitedUntil":row["rateLimitedUntil"],"remainingMs":remaining(row,now),"isActive":active(row)});
    let mut push = |issue: Issue| out.push(issue.view(&target, &evidence, include));
    if terminal(row) {
        push(Issue {
            kind: "terminal_connection_error",
            severity: "critical",
            title: format!("{label} has a terminal account state"),
            recommendation: "Check billing, re-authenticate, or replace the credential before reactivating it.",
            actions: &[],
        });
        return;
    }
    if remaining(row, now) > 0 {
        push(Issue {
            kind: "connection_cooldown",
            severity: "warning",
            title: format!("{label} is in temporary cooldown"),
            recommendation: "Wait for the upstream retry window or clear the cooldown after validating recovery.",
            actions: &[
                (
                    "clear_connection_cooldown",
                    "Clear connection cooldown",
                    "medium",
                ),
                ("deactivate_connection", "Disable this connection", "medium"),
            ],
        });
    } else if stale(row, now) {
        push(Issue {
            kind: "stale_connection_error",
            severity: "info",
            title: format!("{label} has stale error state"),
            recommendation: "Clear stale error fields so the connection is eligible for normal routing again.",
            actions: &[(
                "clear_stale_connection_error",
                "Clear stale error state",
                "low",
            )],
        });
    }
    if !active(row) {
        push(Issue {
            kind: "inactive_connection",
            severity: "info",
            title: format!("{label} is disabled"),
            recommendation: "Reactivate only if this was not intentionally disabled.",
            actions: &[("reactivate_connection", "Reactivate connection", "medium")],
        });
    }
}
fn connection<'a>(p: &'a Provider, id: &Value) -> Option<&'a Value> {
    p.connections.iter().find(|r| r["id"] == *id)
}
fn issues(p: &Provider, now: i64, include: bool) -> Vec<Value> {
    let mut out = vec![];
    let b = &p.breaker;
    if matches!(b["state"].as_str(), Some("OPEN" | "HALF_OPEN")) {
        let open = b["state"] == "OPEN";
        let issue = Issue {
            kind: if open {
                "provider_circuit_open"
            } else {
                "provider_circuit_half_open"
            },
            severity: if open { "critical" } else { "warning" },
            title: if open {
                "Provider circuit breaker is open"
            } else {
                "Provider is probing recovery"
            }
            .into(),
            recommendation: if open {
                "Verify upstream recovery, then reset the provider circuit breaker or wait for the retry window."
            } else {
                "Let the next probe complete or reset the breaker after manual verification."
            },
            actions: &[("clear_provider_breaker", "Reset provider breaker", "medium")],
        };
        let evidence = json!({"state":b["state"],"failureCount":b["failureCount"],"retryAfterMs":b["retryAfterMs"],"lastFailureTime":b["lastFailureTime"]});
        out.push(issue.view(&json!({"provider":b["name"]}), &evidence, include));
    }
    for r in &p.connections {
        connection_issues(r, now, include, &mut out);
    }
    for l in &p.locks {
        let (Some(id), Some(model)) = (text(&l["connectionId"]), text(&l["model"])) else {
            continue;
        };
        let row = connection(p, &l["connectionId"]);
        let terminal = row.is_some_and(terminal);
        let blocked = terminal || row.is_none();
        let issue = Issue {
            kind: "model_lockout",
            severity: if blocked { "info" } else { "warning" },
            title: format!("{model} is locked out for one connection"),
            recommendation: if blocked {
                "Resolve the connection state before clearing model-level lockouts."
            } else {
                "Clear the model lockout after confirming the model quota or availability recovered."
            },
            actions: &[("clear_model_lockout", "Clear model lockout", "medium")],
        };
        let target = json!({"provider":l["provider"],"connectionId":id,"model":model});
        let evidence = json!({"reason":l["reason"],"remainingMs":l["remainingMs"],"failureCount":l["failureCount"],
            "lockedAt":l["lockedAt"],"until":l["until"],"connectionExists":row.is_some(),"terminalConnection":terminal});
        out.push(issue.view(&target, &evidence, include && !blocked));
    }
    out
}
fn provider(id: &str, p: &Provider, now: i64, include: bool) -> Value {
    let issues = issues(p, now, include);
    let n = p.connections.len();
    let enabled = p.connections.iter().filter(|r| active(r)).count();
    let retained = n > 0 && enabled == 0;
    let total = enabled.max(1) as f64;
    let routable = |key: &Value| !retained && connection(p, key).is_none_or(active);
    let count = |filter: fn(&Value, i64) -> bool| {
        let mut all = 0;
        let mut live = 0;
        for row in &p.connections {
            if filter(row, now) {
                all += 1;
                if active(row) {
                    live += 1;
                }
            }
        }
        (all, live as f64)
    };
    let (cooling, c) = count(|r, now| remaining(r, now) > 0);
    let (failed, t) = count(|r, _| terminal(r));
    let (stale, s) = count(stale);
    let locked = p
        .locks
        .iter()
        .filter(|l| routable(&l["connectionId"]))
        .count();
    let b = &p.breaker;
    let penalty = if retained {
        0.0
    } else {
        match b["state"].as_str() {
            Some("OPEN") => 0.35,
            Some("HALF_OPEN") => 0.2,
            _ => 0.0,
        }
    };
    let score = (1.0
        - penalty
        - (c / total) * 0.25
        - (t / total) * 0.35
        - (locked as f64 * 0.05).min(0.2)
        - (s * 0.03).min(0.1))
    .clamp(0., 1.);
    let score = format!("{score:.2}").parse::<f64>().unwrap_or_default();
    let has = |kind: &str| {
        issues
            .iter()
            .any(|i| routable(&i["target"]["connectionId"]) && i["severity"] == kind)
    };
    let state = if has("critical") {
        "down"
    } else if has("warning") {
        "degraded"
    } else {
        "healthy"
    };
    let breaker=(!b.is_null()).then(||json!({"state":b["state"],"failureCount":b["failureCount"],"retryAfterMs":b["retryAfterMs"]}));
    json!({"provider":id,"state":state,"score":score,"issues":issues,"signals":{"circuitBreaker":breaker,
        "connections":{"total":n,"active":enabled,"inactive":n-enabled,"cooldown":cooling,"terminal":failed,"staleErrors":stale},
        "modelLockouts":p.locks.len(),"quotaMonitor":null}})
}
fn report(inputs: Providers, now: i64, healthy: bool, actions: bool) -> Value {
    let mut providers = vec![];
    let mut issues = 0;
    let mut available = 0;
    let mut count = 0;
    let mut good = 0;
    let mut status = "healthy";
    let total = inputs.len();
    for (id, p) in inputs {
        count += p.connections.len();
        let item = provider(&id, &p, now, actions);
        match item["state"].as_str() {
            Some("down") => status = "critical",
            Some("degraded") if status != "critical" => status = "warning",
            Some("healthy") => good += 1,
            _ => {}
        }
        let list = item["issues"].as_array().unwrap();
        issues += list.len();
        available += list
            .iter()
            .map(|i| i["actions"].as_array().unwrap().len())
            .sum::<usize>();
        if healthy || !list.is_empty() {
            providers.push(item);
        }
    }
    json!({"status":status,"checkedAt":iso(now),"providers":providers,"summary":{"providerCount":total,
        "connectionCount":count,"healthyCount":good,"issueCount":issues,"actionableCount":available}})
}
pub(crate) fn for_combos(db: &Connection, locks: &Value, now: i64) -> Result<Value> {
    Ok(report(
        sources(db, locks, None, now, true)?,
        now,
        true,
        false,
    ))
}
pub(crate) async fn handle(
    State(app): State<App>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let flag = |name: &str, default: bool| {
        q.get(name)
            .map_or(default, |v| v == "1" || v.eq_ignore_ascii_case("true"))
    };
    let healthy = flag("includeHealthy", false);
    let actions = flag("includeActions", true);
    let locks = app
        .server
        .as_ref()
        .unwrap()
        .model_locks
        .lock()
        .await
        .observations();
    let result = app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let filter = q
                .get("provider")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(canonical);
            let now = Utc::now().timestamp_millis();
            let inputs = sources(&tx, &locks, filter, now, true)?;
            tx.commit()?;
            Ok(report(inputs, now, healthy, actions))
        })
        .await;
    match result {
        Ok(v) => Json(v).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":{"message":"Failed to build provider health autopilot report"}})),
        )
            .into_response(),
    }
}
