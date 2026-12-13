use super::*;
use chrono::{Datelike, NaiveDate};

#[derive(Default)]
struct Quota<'a> {
    pools: BTreeMap<&'a str, u64>,
    individual: u64,
}
impl<'a> Quota<'a> {
    fn add(&mut self, row: &'a Value, key: &str) {
        let n = number(&row[key]);
        if let Some(id) = row["poolKey"].as_str().filter(|s| !s.is_empty()) {
            let value = self.pools.entry(id).or_default();
            *value = (*value).max(n);
        } else {
            self.individual += n;
        }
    }
    fn total(&self) -> u64 {
        self.individual + self.pools.values().sum::<u64>()
    }
}
fn steady(row: &Value) -> bool {
    matches!(
        row["freeType"].as_str(),
        Some("recurring-daily" | "recurring-monthly" | "keyless")
    )
}
fn gated(row: &Value, gates: &[&str]) -> bool {
    row["gates"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|g| g.as_str().is_some_and(|k| gates.contains(&k)))
}
fn known(row: &Value) -> bool {
    row["eligibilityGate"] != "other" && !gated(row, &["other"])
}
fn fmt(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else {
        format!("{}M", (n as f64 / 1e6).round())
    }
}

// Each allowance is independent. Two rows drawing on the same pool
// contribute its highest limit once within that allowance.
pub(super) fn compute(rows: &[Value], exclude: bool) -> Value {
    let mut regular = Quota::default();
    let mut gated_quota = Quota::default();
    let mut social = Quota::default();
    let mut recurring = Quota::default();
    let mut initial = Quota::default();
    let mut restricted = BTreeSet::new();
    let mut unlimited = BTreeSet::new();
    for row in rows {
        if row["enabled"] == false || (exclude && row["tos"] == "avoid") {
            continue;
        }
        let provider = text(&row["provider"]);
        let needs_identity = row.get("eligibilityGate").is_some()
            || gated(
                row,
                &[
                    "other", "card", "deposit", "kyc", "region", "invite", "waitlist",
                ],
            );
        if needs_identity {
            if steady(row) {
                gated_quota.add(row, "monthlyTokens");
                restricted.insert(provider);
            }
        } else if gated(row, &["phone", "discord", "telegram"]) {
            if steady(row) {
                social.add(row, "monthlyTokens");
            }
        } else if steady(row) {
            regular.add(row, "monthlyTokens");
        } else {
            match text(&row["freeType"]) {
                "recurring-credit" => recurring.add(row, "creditTokens"),
                "one-time-initial" => initial.add(row, "creditTokens"),
                "recurring-uncapped" => {
                    unlimited.insert(provider);
                }
                _ => {}
            }
        }
    }
    let mut boost = 0;
    let mut social_total = social.total();
    for &pool in regular.pools.keys() {
        let entry = &DATA["boosts"][pool];
        let n = number(&entry["boostMonthlyTokens"]);
        if entry["gate"].is_null() || entry["gate"] == "deposit" {
            boost += n;
        } else {
            social_total += n;
        }
    }
    let total = regular.total();
    let first = total + recurring.total() + initial.total();
    let headline = format!(
        "~{} documented free tokens/month (steady), up to ~{} in your first month with signup credits",
        fmt(total),
        fmt(first)
    );
    json!({
        "steadyRecurringTokens":total,"steadyWithRecurringCreditsTokens":total+recurring.total(),
        "firstMonthRealisticTokens":first,"boostMonthlyTokens":boost,"uncappedProviders":unlimited,
        "gatedRecurringTokens":gated_quota.total(),"gatedProviders":restricted,
        "socialGatedRecurringTokens":social_total,"poolCount":regular.pools.len(),"headline":headline
    })
}

fn measured_in_tokens(row: &Value) -> bool {
    let pool = text(&row["poolKey"]);
    let id = text(&row["provider"]);
    DATA["byPool"].get(pool).unwrap_or(&DATA["units"][id]) == "tokens"
}

// Unlike the headline, this ledger counts individual provider/model pairs.
// Keep the larger of a current grant and its peak retired grant, with live
// grants winning ties. Old entries are relevant only for reactivated models.
fn ledger(rows: &[Value], today: NaiveDate) -> (u64, u64) {
    let mut entries = BTreeMap::<_, (u64, u64)>::new();
    for row in rows {
        let n = number(&row["monthlyTokens"]);
        if n > 0 && known(row) && steady(row) && measured_in_tokens(row) && row["enabled"] != false
        {
            let pair = entries.entry(identity(row)).or_default();
            pair.0 = pair.0.max(n);
        }
    }
    let cutoff = today
        .with_year(today.year() - 1)
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(today.year() - 1, 3, 1).unwrap())
        .to_string();
    let today = today.to_string();
    for row in DATA["retired"].as_array().unwrap() {
        let at = text(&row["retiredAt"]);
        if at > today.as_str() || !measured_in_tokens(row) {
            continue;
        }
        let pair = entries.entry(identity(row)).or_default();
        if pair.0 > 0 || at > cutoff.as_str() {
            pair.1 = pair.1.max(number(&row["lastListedMonthlyTokens"]));
        }
    }
    let mut live = 0;
    let mut retired = 0;
    for (a, b) in entries.values() {
        if b > a {
            retired += b;
        } else {
            live += a;
        }
    }
    (live, retired)
}
pub(super) fn row_sum(out: &mut Value, overlay: &Value, entries: &[Value], date: NaiveDate) {
    let feed = &overlay["rowSum"];
    let (live, retired, total) = if feed["method"] == "row-sum-v1" {
        out["rowSumSource"] = json!("radar");
        (
            number(&feed["liveTokensPerMonth"]),
            number(&feed["retiredTokensPerMonth"]),
            number(&feed["totalTokensPerMonth"]),
        )
    } else {
        out["rowSumSource"] = json!("release");
        let (a, b) = ledger(entries, date);
        (a, b, a + b)
    };
    out["rowSum"] = json!({"method":"row-sum-v1","liveTokens":live,"retiredTokens":retired,
        "totalTokens":total,"retiredShare":retired as f64/total.max(1) as f64});
}
