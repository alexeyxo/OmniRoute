use super::*;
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

pub(super) struct Catalog {
    prices: Value,
    aliases: BTreeMap<String, String>,
}
impl Catalog {
    pub(super) fn load(db: &Connection) -> Result<Self> {
        let prices = billing::prices(db)?;
        let mut aliases = BTreeMap::new();
        let mut nodes =
            db.prepare("SELECT id,prefix FROM provider_nodes WHERE prefix IS NOT NULL")?;
        for pair in nodes.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, prefix) = pair?;
            aliases.insert(id.clone(), prefix.clone());
            aliases.insert(prefix, id);
        }
        Ok(Self { prices, aliases })
    }
    pub(super) fn provider(&self, id: &str) -> Option<&Value> {
        pricing(&self.prices, id).or_else(|| pricing(&self.prices, self.aliases.get(id)?))
    }
}
pub(super) fn model<'a>(prices: &'a Value, id: &str) -> Option<&'a Value> {
    lookup(prices, id).or_else(|| lookup(prices, &id.replace('.', "-")))
}
