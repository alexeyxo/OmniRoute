use super::*;
use anyhow::Context;

// Older databases may still contain the original string form of a combo step.
fn slug(s: &str) -> String {
    static SEP: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new("[^a-z0-9]+").unwrap());
    let slug = SEP
        .replace_all(&s.to_lowercase(), "-")
        .trim_matches('-')
        .to_owned();
    if slug.is_empty() { "step".into() } else { slug }
}
pub(super) fn load(db: &Connection, id: &str) -> Result<Value> {
    let combos = dashboard::combo_rows(db)?;
    let names = combos
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect::<BTreeSet<_>>();
    let mut combo = combos
        .iter()
        .find(|v| v["id"] == id)
        .context("Missing rule combo")?
        .clone();
    let name = slug(combo["name"].as_str().unwrap_or("combo"));
    combo["version"] = json!(2);
    if let Some(models) = combo["models"].as_array_mut() {
        for (index, entry) in models.iter_mut().enumerate() {
            let Some(model) = entry
                .as_str()
                .or_else(|| entry["model"].as_str())
                .map(str::trim)
            else {
                continue;
            };
            let provider = model.split_once('/');
            let mut step = if entry.is_object() {
                entry.clone()
            } else {
                json!({})
            };
            let kind = if names.contains(model) {
                step["kind"] = json!("combo-ref");
                step["comboName"] = json!(model);
                "ref"
            } else if let Some((p, pattern)) = provider
                && pattern.contains('*')
            {
                step["kind"] = json!("provider-wildcard");
                step["providerId"] = json!(p);
                step["modelPattern"] = json!(pattern);
                "wildcard"
            } else {
                step["kind"] = json!("model");
                step["model"] = json!(model);
                if let Some((p, _)) = provider {
                    step["providerId"] = json!(p)
                }
                "model"
            };
            if step["weight"].is_null() {
                step["weight"] = json!(0)
            }
            if step["id"].is_null() {
                let mut key = format!("{name}-{kind}-{}-{}", index + 1, slug(model));
                key.truncate(200);
                step["id"] = json!(key);
            }
            *entry = step;
        }
    }
    Ok(combo)
}
