use super::*;

static KNOWN: LazyLock<BTreeMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut known = BTreeMap::new();
    for status in ["supported", "unsupported"] {
        for id in SPEC[status].as_array().unwrap() {
            known.insert(id.as_str().unwrap(), status);
        }
    }
    known
});
fn normalized(model: &str, ws: bool) -> String {
    if let Some((p, m)) = model.split_once('/') {
        let provider = catalog::overrides::provider(p);
        format!("{provider}/{m}")
    } else if ws {
        format!("codex/{model}")
    } else {
        model.into()
    }
}
struct Intent<'a> {
    model: &'a str,
    canonical: String,
    effort: &'a str,
    budget: bool,
    api_key: Option<&'a str>,
    combo: Option<&'a str>,
    connection: Option<&'a str>,
    tags: Vec<String>,
}
impl Intent<'_> {
    fn rank(&self, r: &Value) -> Option<(u8, i64, bool)> {
        if r["enabled"] != true || (r["sourceEffort"] != "any" && r["sourceEffort"] != self.effort)
        {
            return None;
        }
        if self.connection.is_some() != (r["scope"] == "connection") {
            return None;
        }
        let scope = match r["scope"].as_str()? {
            "apiKey" if self.api_key.is_some() && r["apiKeyId"].as_str() == self.api_key => 4,
            "combo" if self.combo.is_some() && r["comboId"].as_str() == self.combo => 3,
            "model" => 2,
            "global" => 1,
            "connection" if r["connectionId"].as_str() == self.connection => 0,
            _ => return None,
        };
        let pattern = r["modelPattern"].as_str();
        let models = [self.model, &self.canonical];
        if let Some(p) = pattern
            && !models.iter().any(|m| dashboard::matches(p, m))
        {
            return None;
        }
        let exact = pattern.is_some_and(|p| {
            !p.contains(['?', '*']) && models.iter().any(|m| m.eq_ignore_ascii_case(p))
        });
        let tags = r["requestTags"].as_array()?;
        if !tags.is_empty() {
            let matches = |tag: &Value| self.tags.iter().any(|t| tag == t);
            if !(if r["tagMatchMode"] == "all" {
                tags.iter().all(matches)
            } else {
                tags.iter().any(matches)
            }) {
                return None;
            }
        }
        Some((scope, r["priority"].as_i64()?, exact))
    }
    fn select<'a>(&self, rules: &'a [Value]) -> Option<&'a Value> {
        // Earlier creation time and then the smaller id win ties in the ordered SQL rows.
        rules
            .iter()
            .rev()
            .filter_map(|r| Some((self.rank(r)?, r)))
            .max_by_key(|(score, _)| *score)
            .map(|(_, r)| r)
    }
    fn effort(&self, r: &Value) -> Value {
        if r["effortMode"] == "inherit"
            || (r["effortMode"] == "default" && (self.effort != "missing" || self.budget))
        {
            if matches!(self.effort, "missing" | "signal") {
                Value::Null
            } else {
                json!(self.effort)
            }
        } else {
            r["targetEffort"].clone()
        }
    }
}
fn capability(
    model: &str,
    effort: &Value,
    required: bool,
    overrides: &BTreeMap<String, Value>,
) -> &'static str {
    if !required || effort == "none" {
        return "supported";
    }
    let target = normalized(model, false);
    let status = KNOWN.get(target.as_str()).copied().unwrap_or("unknown");
    let manual = overrides
        .get(&target)
        .and_then(|v| v["reasoning_efforts"].as_array());
    if status == "unsupported" && manual.is_none() {
        return status;
    }
    if matches!(effort.as_str(), Some("max" | "ultra")) {
        if let Some(allowed) = SPEC["tiers"][&target].as_array().or(manual) {
            return if allowed.contains(effort) {
                "supported"
            } else {
                "unsupported"
            };
        }
        let leaf = target.split_once('/').map_or(target.as_str(), |(_, m)| m);
        if SPEC[effort.as_str().unwrap()]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .any(|base| leaf == base || leaf.strip_prefix(base).is_some_and(|s| s.starts_with('-')))
        {
            return "supported";
        }
        return if status == "unknown" {
            "unknown"
        } else {
            "unsupported"
        };
    }
    if manual.is_some() {
        "supported"
    } else {
        status
    }
}
fn codex(m: &str) -> bool {
    m.split_once('/')
        .is_none_or(|(p, _)| p.eq_ignore_ascii_case("codex") || p.eq_ignore_ascii_case("cx"))
}
pub(super) fn simulate(db: &Connection, v: &Value) -> Result<Response> {
    let key = v["apiKeyId"].as_str();
    let permissions = if let Some(id) = key {
        let Some(record)=db.query_row("SELECT id,allowed_models,allowed_connections,allowed_quotas FROM api_keys WHERE id=?",[id],keys::row).optional()? else{return Ok(reject(404,"API key not found"))};
        Some(record)
    } else {
        None
    };
    let model = v["model"].as_str().unwrap();
    let combo = db
        .query_row("SELECT id FROM combos WHERE name=?", [model], |r| {
            r.get::<_, String>(0)
        })
        .optional()?;
    let ws = v["transport"] == "codex-ws";
    let intent = Intent {
        model,
        canonical: if combo.is_some() {
            model.to_owned()
        } else {
            normalized(model, ws)
        },
        effort: v["effort"]
            .as_str()
            .filter(|s| *s != "any")
            .unwrap_or("missing"),
        budget: v["thinkingBudgetTokens"].is_number(),
        api_key: key,
        combo: combo.as_deref(),
        connection: None,
        tags: tags(&v["requestTags"]),
    };
    let rules = enabled(db)?;
    let Some(r) = intent.select(&rules) else {
        return Ok(ok(json!({"matched":false,"decision":null,"errors":[]})));
    };
    let combo = if let Some(id) = r["targetComboId"].as_str() {
        combo::load(db, id)?
    } else {
        Value::Null
    };
    let target = combo["name"]
        .as_str()
        .or_else(|| r["targetModel"].as_str())
        .unwrap_or(&intent.canonical);
    let effort = intent.effort(r);
    let required = requires(r, &effort, intent.budget);
    let mut errors = vec![];
    let mut warnings = vec![];
    let defs = catalog::overrides::load(db)?;
    let models = combo["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| m.as_str().or_else(|| m["model"].as_str()).unwrap_or(""))
        .collect::<Vec<_>>();
    let status = if combo.is_null() {
        capability(target, &effort, required, &defs)
    } else {
        let statuses = models
            .iter()
            .map(|m| capability(m, &effort, required, &defs))
            .collect::<Vec<_>>();
        let count = statuses.iter().filter(|s| **s == "unsupported").count();
        if count > 0 && count < statuses.len() {
            warnings.push(format!(
                "{count} incompatible combo target(s) will be skipped"
            ))
        }
        if count > 0 && count == statuses.len() {
            "unsupported"
        } else if statuses.contains(&"unknown") {
            "unknown"
        } else {
            "supported"
        }
    };
    if status == "unsupported" {
        errors.push("The configured effort is not supported by the target model".to_owned())
    }
    if status == "unknown" {
        warnings.push("Reasoning capability could not be verified".to_string())
    }
    if ws {
        if !combo.is_null() {
            errors.push(
                if !models.is_empty() && models.iter().all(|m| !m.is_empty() && codex(m)) {
                    "Codex WebSocket transport cannot execute combo targets"
                } else {
                    "Codex WebSocket reasoning rules require a Codex-only target"
                }
                .to_owned(),
            )
        } else if !codex(target) {
            errors.push("Codex WebSocket reasoning rules require a Codex target model".to_string())
        }
    }
    if let Some(p) = permissions {
        let access = quota::access(db, &p, &mut vec![])?;
        let allowed = p["allowedModels"].as_array().unwrap();
        let denied = if let Some(names) = access.models {
            !names.iter().any(|n| n == target)
        } else {
            !allowed.is_empty()
                && !allowed
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|s| dashboard::matches(s, target))
        };
        if denied {
            errors.push(format!(
                "Model \"{target}\" is not allowed for this API key"
            ))
        }
    }
    Ok(ok(
        json!({"matched":true,"decision":{"rule":r,"sourceModel":intent.canonical,"sourceEffort":intent.effort,"targetModel":target,
        "targetCombo":combo,"targetEffort":effort,"capability":status,"requiresReasoning":required,"warnings":warnings},"errors":errors}),
    ))
}

fn requires(r: &Value, effort: &Value, budget: bool) -> bool {
    effort != "none"
        && (!effort.is_null()
            || r["budgetAction"] == "set"
            || (r["budgetAction"] == "preserve" && budget))
}
pub(crate) struct Directive<'a> {
    rule: &'a Value,
    effort: Value,
    required: bool,
    pub target: Option<&'a str>,
}
impl Directive<'_> {
    pub fn compatible(&self, s: &Snapshot, model: &str) -> bool {
        capability(model, &self.effort, self.required, &s.capabilities) != "unsupported"
    }
    pub fn rejection(&self, s: &Snapshot, model: &str) -> Option<Response> {
        if s.combos.iter().any(|c| c.name == model) || self.compatible(s, model) {
            return None;
        }
        Some(bad(format!(
            "Reasoning effort '{}' is not supported by the configured target",
            self.effort.as_str().unwrap_or("null")
        )))
    }
}
pub(crate) fn route<'a>(
    s: &'a Snapshot,
    requested: &str,
    body: &Value,
    key: Option<&keys::Policy>,
    connection: Option<&str>,
) -> Option<Directive<'a>> {
    if s.reasoning.is_empty() {
        return None;
    }
    let (requested, effort, budget) = super::intent::extract(requested, body);
    let combo = s.combos.iter().find(|c| c.name == requested);
    let intent = Intent {
        model: requested,
        canonical: if combo.is_some() {
            requested.to_owned()
        } else {
            normalized(requested, false)
        },
        effort: &effort,
        budget,
        api_key: key.map(|k| k.id.as_str()),
        combo: combo.map(|c| c.id.as_str()),
        connection,
        tags: tags(&body["metadata"]["tags"]),
    };
    let rule = intent.select(&s.reasoning)?;
    let target = if let Some(id) = rule["targetComboId"].as_str() {
        Some(s.combos.iter().find(|c| c.id == id)?.name.as_str())
    } else {
        rule["targetModel"].as_str()
    };
    let effort = intent.effort(rule);
    Some(Directive {
        rule,
        required: requires(rule, &effort, budget),
        effort,
        target,
    })
}
fn remove(body: &mut Value, names: &[&str]) {
    if let Some(map) = body.as_object_mut() {
        for name in names {
            map.remove(*name);
        }
    }
}
fn strip(body: &mut Value, key: &str, names: &[&str]) {
    if let Some(v) = body.get_mut(key) {
        remove(v, names);
        if v.as_object().is_none_or(|m| m.is_empty()) {
            remove(body, &[key])
        }
    }
}
pub(crate) fn apply(body: &mut Value, rule: &Directive<'_>, format: &str) {
    let mode = &rule.rule["effortMode"];
    if mode == "force" {
        remove(
            body,
            &[
                "reasoning_effort",
                "reasoningEffort",
                "effort",
                "thinkingLevel",
                "thinking_level",
            ],
        );
        strip(body, "output_config", &["effort"]);
        strip(body, "reasoning", &["effort"]);
        if !body["thinking"]["budget_tokens"].is_number() {
            remove(body, &["thinking"])
        }
    }
    if mode == "force" && rule.effort == "none" {
        remove(body, &["reasoning", "thinking"]);
        body["reasoning_effort"] = json!("none");
    } else if mode != "inherit" && !rule.effort.is_null() {
        if format == "chat/completions" {
            body["reasoning_effort"] = rule.effort.clone()
        }
        for (key, exclude) in [("output_config", "responses"), ("reasoning", "messages")] {
            if format == exclude {
                continue;
            }
            if !body[key].is_object() {
                body[key] = json!({})
            }
            body[key]["effort"] = rule.effort.clone();
        }
    }
    if rule.effort == "none" || rule.rule["budgetAction"] != "preserve" {
        remove(body, &["thinking_budget", "thinkingBudget"]);
        strip(body, "thinking", &["budget_tokens", "budgetTokens"]);
        strip(
            body,
            "reasoning",
            &["budget_tokens", "budgetTokens", "max_tokens"],
        );
        strip(
            body,
            "generationConfig",
            &["thinkingConfig", "thinking_config"],
        );
        if rule.effort != "none" && rule.rule["budgetAction"] == "set" {
            body["thinking"] = json!({"type":"enabled","budget_tokens":rule.rule["budgetTokens"]})
        }
    }
}
