use super::*;
use builder::{CATALOG, Models};

struct Candidate {
    provider: String,
    model: String,
    reasoning: bool,
    thinking: bool,
    vision: bool,
    tier: String,
}

fn family_matches(family: &str, provider: &str, model: &str) -> bool {
    static CLAUDE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:^|\.)claude-(?:\d[\d.-]*-)?(opus|sonnet|haiku)").unwrap()
    });
    let bare = model.rsplit('/').next().unwrap_or_default().to_lowercase();
    match family {
        "zai" => provider == "zai",
        "qwen" => bare.starts_with("qwen"),
        "kimi"
            if matches!(provider, "kimi-coding" | "kimi-coding-apikey" | "kimi-web")
                && (bare == "k3" || bare.starts_with("k3-") || bare.starts_with("k3.")) =>
        {
            true
        }
        f if f.starts_with("claude-") => CLAUDE.captures(&bare).is_some_and(|m| m[1] == f[7..]),
        _ => bare
            .strip_prefix(family)
            .is_some_and(|s| s.starts_with('-')),
    }
}
impl Candidate {
    fn matches(&self, spec: &Value, provider: &str, id: &str) -> bool {
        if let Some(family) = spec["family"].as_str()
            && !family_matches(family, provider, id)
        {
            return false;
        }
        let category = match spec["category"].as_str() {
            Some("vision" | "multimodal") => self.vision,
            Some("reasoning") => self.reasoning || self.thinking,
            _ => true,
        };
        category
            && match spec["tier"].as_str() {
                Some("pro") => self.tier == "premium",
                Some("free") => self.tier == "free",
                _ => true,
            }
    }
    fn score(&self, pack: &Value, health: f64) -> f64 {
        let w = |key: &str| pack[key].as_f64().unwrap_or_default();
        let mut score = 0.;
        if self.reasoning || self.thinking {
            score += w("taskFit") * 0.6;
        }
        if self.vision {
            score += w("taskFit") * 0.3;
        }
        let count = self.reasoning as u8 + self.thinking as u8 + self.vision as u8;
        score += w("stability") * (count as f64 / 2.).min(1.);
        if self.tier == "premium" {
            score += w("tierPriority");
        }
        if self.tier == "free" {
            score += w("costInv");
        }
        score += w("latencyInv") * 0.5;
        score += w("reliability");
        score += w("health") * health;
        for signal in ["quota", "quality"] {
            score += w(signal) * 0.5;
        }
        score.min(1.)
    }
}
fn chat_id(m: &Value) -> Option<&str> {
    let endpoints = items(&m["supportedEndpoints"]);
    if m["isHidden"] == true
        || m["modelType"].as_str().is_some_and(|x| x != "chat")
        || (!endpoints.is_empty() && !endpoints.iter().any(|x| x == "chat" || x == "responses"))
    {
        return None;
    }
    m["id"]
        .as_str()
        .or_else(|| m.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
}
fn candidates(db: &Connection, spec: &Value) -> Result<Vec<Candidate>> {
    let models = Models::load(db)?;
    let settings = dashboard::values(db, "settings")?;
    let blocked = |p: &str| {
        settings.get("blockedProviders").is_some_and(|v| {
            items(v)
                .iter()
                .any(|x| x == p || *x == CATALOG["providers"][p]["alias"])
        })
    };
    let mut stmt=db.prepare("SELECT provider,id,default_model FROM provider_connections
        WHERE is_active=1 AND (length(coalesce(api_key,''))>0 OR length(coalesce(access_token,''))>0)
        ORDER BY priority,id")?;
    let mut rows = stmt.query([])?;
    let mut result = vec![];
    let mut configured = HashSet::new();
    let mut seen = HashSet::new();
    while let Some(row) = rows.next()? {
        let p = row.get_ref(0)?.as_str()?;
        if blocked(p) {
            continue;
        }
        configured.insert(p.to_owned());
        let key = format!("{}:{}", p, row.get_ref(1)?.as_str()?);
        let mut ids: Vec<_> = models
            .synced
            .get(&key)
            .into_iter()
            .chain(models.custom.get(p))
            .flat_map(items)
            .filter_map(chat_id)
            .collect();
        if ids.is_empty() {
            ids.extend(items(&CATALOG["models"][p]).iter().filter_map(chat_id));
        }
        if ids.is_empty() {
            ids.extend(row.get_ref(2)?.as_str().ok().filter(|s| !s.is_empty()));
        }
        for id in ids {
            let model = format!("{p}/{id}");
            if models.hidden(p, id, "chat") || !seen.insert(model.clone()) {
                continue;
            }
            let caps = &CATALOG["capabilities"][id];
            let c = Candidate {
                provider: p.to_owned(),
                model,
                reasoning: caps[3].as_bool().unwrap_or(true),
                thinking: caps[2] == true,
                vision: caps[4] == true,
                tier: caps[5].as_str().unwrap_or("premium").to_owned(),
            };
            if c.matches(spec, p, id) {
                result.push(c);
            }
        }
    }
    let kind = if spec["family"].is_string() {
        "families"
    } else {
        "regular"
    };
    for row in items(&CATALOG["auto"][kind]) {
        let p = row[0].as_str().unwrap();
        let id = row[1].as_str().unwrap();
        if configured.contains(p) || blocked(p) || models.hidden(p, id, "chat") {
            continue;
        }
        let c = Candidate {
            provider: p.to_owned(),
            model: row[2].as_str().unwrap().to_owned(),
            reasoning: row[3] == true,
            thinking: row[4] == true,
            vision: row[5] == true,
            tier: row[6].as_str().unwrap().to_owned(),
        };
        if c.matches(spec, p, id) {
            result.push(c);
        }
    }
    Ok(result)
}
// Keep every candidate, including when a minimum of 1 would exceed 100%.
fn percentages(mut scores: Vec<f64>) -> Vec<f64> {
    let total: f64 = scores.iter().sum();
    if total <= 0. {
        return scores;
    }
    for w in &mut scores {
        *w = (*w / total * 100.).floor().max(1.);
    }
    let rounded: f64 = scores.iter().sum();
    if rounded > 100. {
        let (last, rest) = scores.split_last_mut().unwrap();
        let mut assigned = 0.;
        for w in rest {
            *w = *w / rounded * 100.;
            assigned += *w;
        }
        *last = 100. - assigned;
    } else {
        for w in scores.iter_mut().take(100 - rounded as usize) {
            *w += 1.;
        }
    }
    scores
}
pub(super) fn apply(db: &Connection, input: Option<Value>) -> Result<Response> {
    let Some(input) = input else {
        return Ok(reply(400, json!({"error":"Invalid JSON body"})));
    };
    let body = match validate::parse("duplicate", &input) {
        Ok(v) => v,
        Err(issues) => return Ok(reply(400, json!({"error":issues[0]["message"]}))),
    };
    let name = body["name"].as_str().unwrap_or_default();
    let spec = &CATALOG["auto"]["templates"][name];
    let Some(pack) = spec["pack"].as_str() else {
        return Ok(reply(
            422,
            json!({"error":format!("Unknown auto-combo template: \"{name}\"")}),
        ));
    };
    let weights = &CATALOG["auto"]["weights"][pack];
    let pool = candidates(db, spec)?;
    if pool.is_empty() {
        return Ok(reply(
            422,
            json!({"error":"No connected providers/models match this auto-combo template"}),
        ));
    }
    let breakers = db
        .prepare("SELECT name,state FROM domain_circuit_breakers")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let scores = percentages(
        pool.iter()
            .map(|c| {
                let health = match breakers.get(&c.provider).map(String::as_str) {
                    Some("OPEN") => 0.,
                    None | Some("CLOSED") => 1.,
                    _ => 0.5,
                };
                c.score(weights, health)
            })
            .collect(),
    );
    let models=pool.into_iter().zip(scores).enumerate().map(|(i,(c,w))|{
        let weight=if w.fract()==0.{json!(w as u32)}else{json!(w)};
        json!({"id":format!("auto-duplicate-{name}-{}",i+1),"kind":"model","model":c.model,"weight":weight})
    }).collect::<Vec<_>>();
    let names: HashSet<String> = db
        .prepare("SELECT name FROM combos")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let base = format!("static-{}", name.trim_start_matches("auto/"));
    let mut unique = base.clone();
    for i in 2.. {
        if !names.contains(&unique) {
            break;
        }
        unique = format!("{base} {i}");
    }
    let mut combo = json!({"name":unique,"models":models,"strategy":body["strategy"].as_str().unwrap_or("priority"),"description":format!("{name} @ {}",now()),"config":{"sourceAutoCombo":name,"weightPack":weights},"version":2});
    steps::normalize(&mut combo, &names);
    Ok(reply(201, insert(db, combo)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_snapshot_can_be_read_by_the_router() {
        let weights = percentages(vec![1.; 125]);
        assert_eq!(weights.iter().sum::<f64>(), 100.);
        let models = weights
            .into_iter()
            .enumerate()
            .map(|(i, w)| json!({"model":format!("local/model{i}"),"weight":w}))
            .collect::<Vec<_>>();
        let combo: Combo =
            serde_json::from_value(json!({"name":"test","strategy":"weighted","models":models}))
                .unwrap();
        assert_eq!(combo.models.len(), 125);
        assert!(
            combo
                .models
                .iter()
                .all(|entry| (entry.pair().1 - 0.8).abs() < 1e-9)
        );
    }
}
