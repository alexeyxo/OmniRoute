use super::*;
use std::collections::BTreeSet;

const EDIT: &str = "open_combo_editor";
const TEST: &str = "run_combo_test";
const PROVIDER: &str = "open_provider_health_autopilot";
const LIMITS: &str = "review_quota_limits";
const PRICING: &str = "review_pricing";
fn action(k: &str, target: &Value) -> Value {
    let test = format!("/dashboard/combos?test={}", strval(&target["comboId"]));
    let (label, href) = match k {
        EDIT => ("Open combo editor", "/dashboard/combos"),
        TEST => ("Run combo test", test.as_str()),
        PROVIDER => ("Open provider autopilot", "/dashboard/health"),
        LIMITS => ("Review quota limits", "/dashboard/providers"),
        _ => ("Review pricing data", "/dashboard/settings"),
    };
    json!({"type":k,"mode":"manual","label":label,"href":href,"target":target})
}

fn details(kind: &str) -> (&'static str, &'static str, &'static [&'static str]) {
    match kind {
        "combo_no_targets" => (
            "Combo has no executable targets",
            "Open the combo editor and add at least one reachable provider/model target.",
            &[EDIT],
        ),
        "combo_no_recent_traffic" => (
            "No recent combo traffic",
            "Run a combo test or send traffic before relying on health trends.",
            &[TEST],
        ),
        "combo_low_success_rate" => (
            "Combo success rate is below target",
            "Inspect failing targets and test fallback order before increasing traffic.",
            &[TEST, EDIT],
        ),
        "usage_skew_high" => (
            "Traffic is concentrated on few targets",
            "Review strategy weights or fallback order to avoid overloading one target.",
            &[EDIT],
        ),
        "target_low_success_rate" => (
            "Target success rate is degraded",
            "Run a focused combo test and consider changing order, weight, or credentials.",
            &[TEST, EDIT],
        ),
        "target_last_error" => (
            "Target failed on its latest request",
            "Check provider/account health before sending more traffic to this target.",
            &[PROVIDER, TEST],
        ),
        "target_quota_exhausted" => (
            "Target quota is exhausted",
            "Move traffic away from this target or rotate credentials until quota resets.",
            &[LIMITS, EDIT],
        ),
        "target_low_quota" => (
            "Target quota is running low",
            "Review provider quota and rebalance traffic before the target is exhausted.",
            &[LIMITS, EDIT],
        ),
        "provider_health_issue" => (
            "Provider health issue affects combo target",
            "Review provider health autopilot details.",
            &[PROVIDER, EDIT],
        ),
        "forecast_quota_risk" => (
            "Forecast predicts quota pressure",
            "Rebalance targets or review quotas before the forecast horizon is reached.",
            &[LIMITS, EDIT],
        ),
        "data_quality_gap" => (
            "Forecast data quality is incomplete",
            "Add pricing/quota data or generate more traffic to improve autopilot confidence.",
            &[PRICING, LIMITS],
        ),
        _ => unreachable!(),
    }
}

struct Issues<'a> {
    combo: &'a Value,
    actions: bool,
    list: Vec<Value>,
}

impl Issues<'_> {
    fn add(&mut self, kind: &str, level: &str, t: &Value, evidence: Value) {
        let c = self.combo;
        let mut target = json!({"comboId":c["comboId"],"comboName":c["comboName"]});
        if !t.is_null() {
            for k in ["provider", "connectionId", "executionKey", "model"] {
                target[k] = t[k].clone()
            }
        }
        let id = [
            "cha",
            kind,
            strval(&c["comboId"]),
            strval(&t["executionKey"]),
            strval(&t["provider"]),
        ]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("_")
        .encode_utf16()
        .map(|n| {
            if n < 128 && ((n as u8).is_ascii_alphanumeric() || b"_.:-".contains(&(n as u8))) {
                n as u8 as char
            } else {
                '_'
            }
        })
        .collect::<String>();
        let (title, recommendation, kinds) = details(kind);
        let actions: Vec<_> = kinds
            .iter()
            .filter(|_| self.actions)
            .map(|k| action(k, &target))
            .collect();
        self.list.push(json!({
            "id": id,
            "kind": kind,
            "severity": level,
            "title": evidence["providerTitle"].as_str().unwrap_or(title),
            "recommendation": evidence["providerRecommendation"].as_str().unwrap_or(recommendation),
            "target": target,
            "evidence": evidence,
            "actions": actions
        }));
    }
    fn target(&mut self, t: &Value, providers: &[Value]) {
        let success = num(&t["successRate"]);
        if num(&t["requests"]) >= 3. && success < 80. {
            self.add(
                "target_low_success_rate",
                severity(success < 50.),
                t,
                json!({"successRate":success,"requests":t["requests"]}),
            )
        }
        if t["lastStatus"] == "error" {
            self.add(
                "target_last_error",
                "warning",
                t,
                json!({"lastStatus":"error","lastUsedAt":t["lastUsedAt"]}),
            )
        }
        let quota =
            json!({"quotaScope":t["quotaScope"],"quotaRemainingPct":t["quotaRemainingPct"]});
        if t["quotaIsExhausted"] == true {
            self.add("target_quota_exhausted", "critical", t, quota)
        } else if let Some(n) = t["quotaRemainingPct"].as_f64()
            && n < 15.
        {
            self.add("target_low_quota", severity(n < 5.), t, quota)
        }
        for p in providers {
            let issues = items(&p["issues"]);
            let affected = |id: &Value| {
                issues
                    .iter()
                    .any(|i| i["severity"] != "info" && i["target"]["connectionId"] == *id)
            };
            for i in issues {
                let conn = &i["target"]["connectionId"];
                if i["target"]["provider"] != t["provider"]
                    || conn.is_string()
                        && t["connectionId"].is_string()
                        && t["connectionId"] != *conn
                {
                    continue;
                }
                let eligible = items(&t["eligibleConnectionIds"]);
                let fallback = t["connectionId"].is_null()
                    && conn.is_string()
                    && !eligible.is_empty()
                    && (!eligible.contains(conn) || eligible.iter().any(|id| !affected(id)));
                let mut evidence = json!({
                    "providerKind": i["kind"],
                    "providerTitle": i["title"],
                    "providerRecommendation": i["recommendation"]
                });
                if let Some(fields) = i["evidence"].as_object() {
                    evidence.as_object_mut().unwrap().extend(fields.clone())
                }
                evidence["hasUnpinnedFallbackCapacity"] = json!(fallback);
                evidence["eligibilityProven"] = json!(t["eligibleConnectionIds"].is_array());
                evidence["eligibleConnectionIds"] = t["eligibleConnectionIds"].clone();
                self.add(
                    "provider_health_issue",
                    if fallback {
                        "info"
                    } else {
                        i["severity"].as_str().unwrap_or("warning")
                    },
                    t,
                    evidence,
                )
            }
        }
    }
    fn predictions(&mut self, f: &Value, providers: &[Value]) {
        let q = &f["quotaRisk"];
        let d = &f["dataQuality"];
        let low = matches!(strval(&f["confidence"]), "no_data" | "low");
        let pct = num(&d["pricingCoveragePct"]);
        let gap = low || pct < 100. || matches!(strval(&d["quotaCoverage"]), "none" | "partial");
        if matches!(strval(&q["level"]), "medium" | "high" | "critical") {
            let key = &q["worstTargetExecutionKey"];
            let worst = items(&f["targets"])
                .iter()
                .find(|x| x["executionKey"] == *key)
                .unwrap_or(&Value::Null);
            let ids = if worst["connectionId"].is_string() {
                json!([worst["connectionId"]])
            } else {
                items(&self.combo["targetHealth"])
                    .iter()
                    .find(|x| x["executionKey"] == *key)
                    .map(|t| t["eligibleConnectionIds"].clone())
                    .unwrap_or_default()
            };
            let monitored: BTreeSet<_> = providers
                .iter()
                .filter(|p| p["provider"] == worst["provider"])
                .flat_map(|p| items(&p["signals"]["quotaMonitor"]["monitoredConnectionIds"]))
                .filter_map(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .collect();
            let ambiguous = worst.is_null() || items(&ids).is_empty();
            let covered = !ambiguous && items(&ids).iter().all(|id| monitored.contains(strval(id)));
            let diagnostic = !covered || low || d["quotaCoverage"] == "none";
            self.add(
                "forecast_quota_risk",
                if diagnostic {
                    "info"
                } else {
                    severity(q["level"] == "critical")
                },
                &Value::Null,
                json!({
                    "risk": q["level"],
                    "projectedWorstRemainingPct": q["projectedWorstRemainingPct"],
                    "timeToExhaustDays": q["timeToExhaustDays"],
                    "confidence": f["confidence"],
                    "quotaCoverage": d["quotaCoverage"],
                    "worstTargetExecutionKey": key,
                    "worstTargetProvider": worst["provider"],
                    "worstTargetRelevantConnectionIds": ids,
                    "monitoredConnectionIds": monitored,
                    "quotaMonitorCoverageAmbiguous": ambiguous,
                    "hasDataQualityGap": gap,
                    "hasQuotaMonitorCoverage": covered,
                    "diagnosticOnly": diagnostic
                }),
            );
        }
        if gap {
            self.add(
                "data_quality_gap",
                if !low && num(&f["history"]["requests"]) > 0. && pct < 80. {
                    "warning"
                } else {
                    "info"
                },
                &Value::Null,
                json!({
                    "confidence": f["confidence"],
                    "pricingCoveragePct": pct,
                    "quotaCoverage": d["quotaCoverage"],
                    "notes": d["notes"]
                }),
            )
        }
    }
}

fn severity(critical: bool) -> &'static str {
    if critical { "critical" } else { "warning" }
}

fn penalty(i: &Value) -> i32 {
    match strval(&i["severity"]) {
        "critical" => 35,
        "warning" => 15,
        _ => 5,
    }
}

fn evaluate(c: &Value, f: &Value, providers: &[Value], actions: bool) -> Value {
    let mut issues = Issues {
        combo: c,
        actions,
        list: vec![],
    };
    let p = &c["performance"];
    let requests = num(&p["totalRequests"]);
    let rate = num(&p["successRate"]);
    let gini = &c["usageSkew"]["giniCoefficient"];
    let targets = items(&c["targetHealth"]);
    if targets.is_empty() {
        issues.add(
            "combo_no_targets",
            "critical",
            &Value::Null,
            json!({"targetCount":0}),
        )
    }
    if requests == 0. {
        issues.add(
            "combo_no_recent_traffic",
            "info",
            &Value::Null,
            json!({"totalRequests":0}),
        )
    }
    if requests >= 5. && rate < 0.9 {
        issues.add(
            "combo_low_success_rate",
            severity(rate < 0.7),
            &Value::Null,
            json!({"successRate":rate,"totalRequests":requests}),
        )
    }
    if num(gini) >= 0.65 && requests > 0. {
        issues.add(
            "usage_skew_high",
            "warning",
            &Value::Null,
            json!({"giniCoefficient":gini}),
        )
    }
    for t in targets {
        issues.target(t, providers)
    }
    issues.predictions(f, providers);
    let mut list = issues.list;
    list.sort_by_key(|i| -penalty(i));
    let state = match list.first().map(penalty) {
        Some(35) => "down",
        Some(15) => "degraded",
        _ => "healthy",
    };
    let score = (100 - list.iter().map(penalty).sum::<i32>()).max(0);
    let count = list
        .iter()
        .filter(|v| v["kind"] == "provider_health_issue")
        .count();
    json!({
        "comboId": c["comboId"],
        "comboName": c["comboName"],
        "strategy": c["strategy"],
        "state": state,
        "score": score,
        "issues": list,
        "signals": {
            "totalRequests": requests,
            "successRate": rate,
            "avgLatencyMs": p["avgLatencyMs"],
            "worstQuotaRemainingPct": c["quotaHealth"]["worstRemainingPct"],
            "forecastRisk": f["quotaRisk"]["level"],
            "forecastConfidence": f["confidence"],
            "usageSkew": gini,
            "targetCount": targets.len(),
            "providerIssueCount": count,
            "dataQualityNotes": f["dataQuality"]["notes"]
        }
    })
}

pub(super) fn report(
    s: &Snapshot,
    health: &Value,
    f: &Value,
    healthy: bool,
    actions: bool,
) -> Result<Value> {
    let providers = crate::resilience::for_combos(s.db, s.locks, s.now.timestamp_millis())?;
    let mut combos = vec![];
    let (mut good, mut degraded, mut down, mut issues, mut suggestions) = (0, 0, 0, 0, 0);
    for c in items(&health["combos"]) {
        if s.all
            .get(strval(&c["comboName"]))
            .is_some_and(|v| v["isActive"] == false)
        {
            continue;
        }
        let item = evaluate(c, found(f, c), items(&providers["providers"]), actions);
        issues += items(&item["issues"]).len();
        for i in items(&item["issues"]) {
            suggestions += items(&i["actions"]).len()
        }
        match strval(&item["state"]) {
            "down" => down += 1,
            "degraded" => degraded += 1,
            _ => good += 1,
        }
        if healthy || item["state"] != "healthy" {
            combos.push(item)
        }
    }
    Ok(json!({
        "status": if down>0{"critical"}else if degraded>0{"warning"}else{"healthy"},
        "checkedAt": s.stamp(),
        "timeRange": s.range,
        "horizon": s.horizon,
        "combos": combos,
        "summary": {
            "comboCount": good+down+degraded,
            "healthyCount": good,
            "degradedCount": degraded,
            "downCount": down,
            "issueCount": issues,
            "suggestionCount": suggestions,
            "actionableCount": suggestions
        }
    }))
}
