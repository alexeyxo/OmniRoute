use super::*;

pub(super) struct Menu {
    pub ids: Vec<String>,
    pub generated: BTreeMap<String, String>,
    targets: Vec<(String, String)>,
}
impl Menu {
    pub fn description<'a>(&'a self, id: &str, overrides: &'a Value) -> &'a str {
        overrides[id]
            .as_str()
            .or_else(|| {
                self.targets
                    .iter()
                    .filter(|(_, model)| model == id)
                    .find_map(|(provider, _)| overrides[format!("{provider}/{id}")].as_str())
            })
            .unwrap_or(&self.generated[id])
    }
}
fn target(raw: &str) -> (String, String) {
    static SUFFIX: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\[[0-9]+[kKmM]?\]$").unwrap());
    let clean = SUFFIX.replace(raw, "");
    let clean = clean.trim();
    let known = items(&SPEC["decision"]["qualifiedIds"])
        .binary_search_by(|id| id.as_str().unwrap().cmp(clean))
        .is_ok();
    if !known
        && let Some((prefix, id)) = clean.split_once('/')
        && !id.trim().is_empty()
    {
        let provider = prefix.trim();
        let provider = SPEC["aliases"][provider].as_str().unwrap_or(provider);
        return (provider.into(), id.trim().into());
    }
    (
        "unknown".into(),
        if clean.is_empty() { raw } else { clean }.into(),
    )
}
fn lookup<'a>(object: &'a Value, key: &str) -> Option<&'a Value> {
    object.get(key).or_else(|| {
        object
            .as_object()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    })
}
fn pricing<'a>(prices: &'a Value, provider: &str) -> Option<&'a Value> {
    let aliases = &SPEC["decision"]["pricingAliases"];
    lookup(prices, provider)
        .or_else(|| lookup(prices, lookup(aliases, provider)?.as_str()?))
        .or_else(|| {
            aliases.as_object()?.iter().find_map(|(id, alias)| {
                if alias.as_str()?.eq_ignore_ascii_case(provider) {
                    lookup(prices, id)
                } else {
                    None
                }
            })
        })
        .or_else(|| lookup(prices, provider.strip_suffix("-cn")?))
}
fn rate(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite() && *n >= 0.)
}
fn cost(prices: &Value, id: &str) -> Option<f64> {
    let row = lookup(prices, id).or_else(|| lookup(prices, &id.replace('.', "-")))?;
    let input = rate(&row["input"])?;
    Some(rate(&row["output"]).map_or(input, |output| input * 0.6 + output * 0.4))
}
fn display(price: f64) -> String {
    // Three significant digits, with insignificant trailing zeroes removed.
    let rounded = format!("{price:.2e}").parse::<f64>().unwrap_or(price);
    if rounded != 0. && !(1e-6..1e21).contains(&rounded) {
        let s = format!("{rounded:e}");
        if rounded >= 1e21 {
            s.replace('e', "e+")
        } else {
            s
        }
    } else {
        rounded.to_string()
    }
}

pub(super) fn build(db: &Connection, models: &[Value]) -> Result<Menu> {
    let prices = billing::prices(db)?;
    let mut aliases = BTreeMap::new();
    let mut nodes = db.prepare("SELECT id,prefix FROM provider_nodes WHERE prefix IS NOT NULL")?;
    for pair in nodes.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, prefix) = pair?;
        aliases.insert(id.clone(), prefix.clone());
        aliases.insert(prefix, id);
    }
    let mut ids = vec![];
    let mut seen = HashSet::new();
    let mut targets = vec![];
    let mut costs = BTreeMap::new();
    for raw in models.iter().filter_map(Value::as_str) {
        let (provider, model) = target(raw);
        if seen.insert(model.clone()) && ids.len() < 50 {
            ids.push(model.clone());
        }
        let key = (provider, model);
        if costs.contains_key(&key) {
            continue;
        }
        let (provider, model) = &key;
        let price = pricing(&prices, provider)
            .or_else(|| pricing(&prices, aliases.get(provider)?))
            .and_then(|rows| cost(rows, model).or_else(|| cost(rows, model.rsplit_once('/')?.1)));
        targets.push(key.clone());
        costs.insert(key, price);
    }
    // Missing prices use the median of all distinct provider/model pairs,
    // including candidates beyond the menu cap.
    let mut known: Vec<_> = costs.values().filter_map(|x| *x).collect();
    known.sort_by(f64::total_cmp);
    let mid = known.len() / 2;
    let fallback = if known.is_empty() {
        1.
    } else if known.len() % 2 == 1 {
        known[mid]
    } else {
        (known[mid - 1] + known[mid]) * 0.5
    };
    let mut cheapest = BTreeMap::new();
    for ((_, model), value) in costs {
        let value = value.unwrap_or(fallback);
        cheapest
            .entry(model)
            .and_modify(|v: &mut f64| *v = v.min(value))
            .or_insert(value);
    }
    let mut ranks: Vec<_> = ids.iter().map(|id| cheapest[id]).collect();
    ranks.sort_by(f64::total_cmp);
    ranks.dedup();
    let generated = ids
        .iter()
        .map(|id| {
            let mut description = format!("Model {id}");
            if ranks.len() > 1 {
                let price = cheapest[id];
                let rank = ranks.iter().position(|p| *p == price).unwrap() + 1;
                description.push_str(&format!(
                    "; estimated cost ${} per 1M tokens (cost rank {rank} of {}, 1 = cheapest)",
                    display(price),
                    ranks.len()
                ));
            }
            (id.clone(), description)
        })
        .collect();
    Ok(Menu {
        ids,
        targets,
        generated,
    })
}
