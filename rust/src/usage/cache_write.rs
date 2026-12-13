// Values are cumulative counters. A missing field in a later SSE frame
// carries no information about an earlier reported count, including zero.
use serde_json::Value;
#[derive(Default)]
pub(crate) struct Receipt {
    pub total: Option<u64>,
    pub short: Option<u64>,
    pub long: Option<u64>,
    invalid: bool,
    inconsistent: bool,
    explicit_total: bool,
}

impl Receipt {
    fn merge(&mut self, total: &Value, short: &Value, long: &Value, status: &Value) {
        self.invalid |= status == "invalid";
        self.inconsistent |= status == "inconsistent";
        if !total.is_null() {
            if let Some(n) = total
                .as_u64()
                .or_else(|| total.as_str()?.trim().parse().ok())
            {
                self.total = Some(n);
                self.explicit_total = true;
            } else {
                self.invalid = true;
            }
        }
        for (v, target) in [(short, &mut self.short), (long, &mut self.long)] {
            if !v.is_null() {
                if let Some(n) = v.as_u64() {
                    *target = Some(n);
                } else {
                    self.invalid = true;
                }
            }
        }
        if !self.explicit_total && !self.invalid {
            self.total = self.short.zip(self.long).map(|(a, b)| a.saturating_add(b));
        }
    }
    pub fn observe(&mut self, v: &Value) {
        if !v.is_object() {
            return;
        }
        let p = &v["prompt_tokens_details"];
        let i = &v["input_tokens_details"];
        let total = [
            &v["cache_creation_input_tokens"],
            &p["cache_creation_tokens"],
            &i["cache_creation_tokens"],
            &p["cache_creation_input_tokens"],
            &i["cache_creation_input_tokens"],
            &p["cache_write_tokens"],
            &i["cache_write_tokens"],
            &v["cache_write_tokens"],
            &v["cacheCreation"],
            &v["cache_created_input_tokens"],
        ]
        .into_iter()
        .find(|x| !x.is_null())
        .unwrap_or(&Value::Null);
        let tiers = [v, p, i]
            .into_iter()
            .map(|v| &v["cache_creation"])
            .find(|x| !x.is_null())
            .unwrap_or(&Value::Null);
        self.invalid |= !tiers.is_null() && !tiers.is_object();
        self.merge(
            total,
            &tiers["ephemeral_5m_input_tokens"],
            &tiers["ephemeral_1h_input_tokens"],
            &v["cache_creation_tier_status"],
        );
    }
    pub fn from_row(row: &Value) -> Self {
        let mut receipt = Self::default();
        receipt.merge(&row["written"], &row["short"], &row["long"], &row["tier"]);
        receipt
    }
    pub fn status(&self) -> &'static str {
        let both = self.short.is_some() && self.long.is_some();
        let sum = self
            .short
            .unwrap_or(0)
            .saturating_add(self.long.unwrap_or(0));
        if self.invalid {
            "invalid"
        } else if self.inconsistent || self.total.is_some_and(|n| sum > n || (both && sum != n)) {
            "inconsistent"
        } else if both {
            "reported"
        } else if self.short.is_some() || self.long.is_some() {
            "partial"
        } else {
            "unknown"
        }
    }
}
