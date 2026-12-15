use crate::config::{Provider, valid_name};
use anyhow::{Result, bail, ensure};
use rand::{Rng, seq::SliceRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn enabled() -> bool {
    true
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Combo {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub models: Vec<Entry>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
    #[serde(default)]
    strategy: Strategy,
    #[serde(default = "enabled")]
    pub is_active: bool,
    #[serde(default)]
    pub is_hidden: bool,
}
impl Combo {
    pub(crate) fn strategy_name(&self) -> Value {
        serde_json::json!(self.strategy)
    }
    pub fn mode(&self) -> &str {
        match self.strategy {
            Strategy::CostOptimized => "cost",
            Strategy::Lkgp => "lkgp",
            Strategy::ContextRelay => "context-relay",
            Strategy::P2c => "p2c",
            Strategy::Auto => self
                .extra
                .get("config")
                .and_then(|c| c["auto"]["routingStrategy"].as_str())
                .unwrap_or("rules"),
            _ => "",
        }
    }
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Entry {
    Name(String),
    Weighted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(alias = "comboName")]
        model: String,
        #[serde(default)]
        weight: f64,
    },
}
impl Entry {
    pub(crate) fn step_id(&self, combo: &str, index: usize, nested: bool) -> String {
        if let Self::Weighted { id: Some(id), .. } = self
            && !id.trim().is_empty()
        {
            return id.trim().chars().take(200).collect();
        }
        crate::admin::step_id(
            combo,
            if nested { "ref" } else { "model" },
            index,
            self.pair().0,
        )
    }
    pub fn pair(&self) -> (&str, f64) {
        match self {
            Self::Name(s) => (s, 0.),
            Self::Weighted { model, weight, .. } => (model, *weight),
        }
    }
}
#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Strategy {
    #[default]
    Priority,
    QuotaShare,
    RoundRobin,
    Random,
    StrictRandom,
    Weighted,
    LeastUsed,
    ContextOptimized,
    CostOptimized,
    Auto,
    ContextRelay,
    FillFirst,
    Lkgp,
    P2c,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Target {
    pub index: usize,
    pub model: String,
}
#[derive(Clone)]
pub struct Routes {
    pub providers: Vec<Provider>,
    pub default: Option<String>,
    pub aliases: BTreeMap<String, String>,
}
pub(crate) const MAX_EXPANDED_TARGETS: usize = 256;
impl Routes {
    fn index(&self, id: &str) -> Result<usize> {
        self.providers
            .iter()
            .position(|p| id == p.id || id == p.alias)
            .ok_or_else(|| anyhow::anyhow!("Unknown or inactive provider: {id}"))
    }
    pub(crate) fn discovery_target<'a>(&self, id: &'a str) -> &'a str {
        id.strip_prefix("claude/")
            .filter(|inner| {
                inner.split_once('/').is_some_and(|(alias, model)| {
                    self.providers.iter().any(|p| {
                        p.alias == alias
                            && p.custom_listing
                                .iter()
                                .any(|(m, enabled)| *enabled && m == model)
                    })
                })
            })
            .unwrap_or(id)
    }
    pub(crate) fn target(&self, id: &str, pin: Option<&str>) -> Result<Target> {
        ensure!(
            !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control),
            "Invalid model"
        );
        let id = self.discovery_target(id);
        let (index, model) = if let Some((prefix, model)) = id.split_once('/') {
            let index = self.index(prefix)?;
            if let Some(pin) = pin {
                ensure!(
                    self.index(pin)? == index,
                    "Model does not belong to requested provider"
                )
            }
            (index, model)
        } else if let Some(pin) = pin {
            (self.index(pin)?, id)
        } else {
            let mut unique = HashSet::new();
            let mut matches = self
                .providers
                .iter()
                .enumerate()
                .filter(|(_, p)| p.models.contains_key(id) && unique.insert(&p.id));
            let index = match (matches.next(), matches.next()) {
                (Some((i, _)), None) => i,
                _ if self.default.is_some() => self.index(self.default.as_deref().unwrap())?,
                _ if self.providers.len() == 1 && self.providers[0].connection.is_none() => 0,
                _ => bail!("Specify provider/model or configure default_provider"),
            };
            (index, id)
        };
        ensure!(!model.trim().is_empty(), "Missing provider model");
        Ok(Target {
            index,
            model: model.to_string(),
        })
    }
    pub fn validate(&self, combos: &[Combo]) -> Result<()> {
        let mut names = HashSet::new();
        for c in combos {
            ensure!(
                c.name.split('/').all(valid_name)
                    && names.insert(&c.name)
                    && !self.aliases.contains_key(&c.name),
                "Invalid or duplicate combo: {}",
                c.name
            );
            ensure!(
                !c.models.is_empty() && c.models.len() <= 64,
                "Combos require 1 to 64 entries"
            );
        }
        for name in names.into_iter().chain(self.aliases.keys()) {
            ensure!(name.split('/').all(valid_name), "Invalid alias");
            self.expand(name, combos, &mut Counters::default(), 0, &mut vec![], true)?;
        }
        Ok(())
    }
    pub fn resolve(
        &self,
        id: &str,
        pin: Option<&str>,
        combos: &[Combo],
        stats: &mut Counters,
    ) -> Result<Vec<Target>> {
        if pin.is_some() {
            return Ok(vec![self.target(id, pin)?]);
        }
        let mut targets = vec![];
        self.expand(id, combos, stats, 0, &mut targets, false)?;
        let mut seen = HashSet::new();
        targets.retain(|t| seen.insert(t.clone()));
        ensure!(!targets.is_empty(), "No active models");
        Ok(targets)
    }
    fn expand(
        &self,
        name: &str,
        combos: &[Combo],
        stats: &mut Counters,
        depth: usize,
        out: &mut Vec<Target>,
        validate: bool,
    ) -> Result<()> {
        ensure!(out.len() < MAX_EXPANDED_TARGETS, "Too many expanded routes");
        if let Some(alias) = self.aliases.get(name) {
            ensure!(depth < 4, "Cyclic or deeply nested alias: {name}");
            return self.expand(alias, combos, stats, depth + 1, out, validate);
        }
        let Some(combo) = combos.iter().find(|c| c.name == name) else {
            out.push(self.target(name, None)?);
            return Ok(());
        };
        ensure!(depth <= 3, "Cycle or max combo depth exceeded at {name}");
        if !validate && !combo.is_active {
            return Ok(());
        }
        ensure!(!combo.models.is_empty(), "Empty combo");
        let mut list: Vec<_> = combo.models.iter().map(Entry::pair).collect();
        let start = out.len();
        if !validate {
            match combo.strategy {
                Strategy::RoundRobin => {
                    let i = stats.next.entry(name.to_owned()).or_default();
                    let n = list.len();
                    list.rotate_left(*i % n);
                    *i = (*i + 1) % n;
                }
                Strategy::Random => list.shuffle(&mut rand::rng()),
                Strategy::StrictRandom => {
                    let names = list.iter().map(|v| v.0.to_owned()).collect::<Vec<_>>();
                    list.swap(0, stats.draw(&format!("combo:{name}"), &names));
                }
                Strategy::Weighted => {
                    list.sort_by(|a, b| b.1.total_cmp(&a.1));
                    let total: f64 = list.iter().map(|x| x.1.max(0.)).sum();
                    if total > 0. && total.is_finite() {
                        let mut x = rand::rng().random_range(0.0..total);
                        for i in 0..list.len() {
                            if x < list[i].1.max(0.) {
                                let first = list.remove(i);
                                list.insert(0, first);
                                break;
                            }
                            x -= list[i].1.max(0.);
                        }
                    }
                }
                _ => {}
            }
        }
        for (model, _) in list {
            // A temporarily disabled account should not block later combo members.
            if !validate
                && self.providers.iter().any(|p| p.connection.is_some())
                && !self.aliases.contains_key(model)
                && !combos.iter().any(|c| c.name == model)
                && self.target(model, None).is_err()
            {
                continue;
            }
            self.expand(model, combos, stats, depth + 1, out, validate)?;
        }
        if !validate {
            match combo.strategy {
                Strategy::LeastUsed => {
                    out[start..].sort_by_key(|t| stats.used.get(t).copied().unwrap_or(0))
                }
                Strategy::ContextOptimized => out[start..].sort_by_key(|t| {
                    std::cmp::Reverse(
                        self.providers[t.index]
                            .models
                            .get(&t.model)
                            .and_then(|m| m.context),
                    )
                }),
                Strategy::StrictRandom => out.truncate(start + 1),
                _ => {}
            }
        }
        Ok(())
    }
    pub fn catalog(&self, combos: &[Combo]) -> Vec<Value> {
        let created = timestamp();
        let mut rows = Vec::new();
        for name in combos
            .iter()
            .filter(|c| c.is_active && !c.is_hidden)
            .map(|c| &c.name)
            .chain(self.aliases.keys().filter(|name| {
                // Defaults may refer to providers that have never been connected.
                self.resolve(name, None, combos, &mut Counters::default())
                    .is_ok()
            }))
        {
            rows.push(json!({"id":name,"object":"model","created":created,"owned_by":"combo","root":name,"parent":null,"permission":[]}));
        }
        for p in &self.providers {
            for (id, m) in &p.models {
                let alias = format!("{}/{id}", p.alias);
                let mut row = json!({"id":alias,"object":"model","created":created,"root":id,"parent":null,"permission":[],"owned_by":p.id});
                if let Some(context) = m.context {
                    row["context_length"] = context.into()
                }
                if let Some(t) = &m.r#type {
                    row["type"] = json!(t)
                }
                if let Some(d) = m.dimensions {
                    row["dimensions"] = d.into()
                }
                if p.alias != p.id {
                    rows.push(row.clone());
                    row["parent"] = alias.into();
                    row["id"] = format!("{}/{id}", p.id).into();
                }
                rows.push(row);
            }
        }
        rows
    }
}

#[derive(Default, Clone)]
pub struct Counters {
    next: HashMap<String, usize>,
    pub(crate) oneproxy_cursor: usize,
    decks: HashMap<String, (Vec<String>, Vec<usize>)>,
    pub used: HashMap<Target, u64>,
}

impl Counters {
    pub fn draw(&mut self, key: &str, names: &[String]) -> usize {
        let (members, deck) = self.decks.entry(key.into()).or_default();
        if members != names || deck.is_empty() {
            *members = names.to_owned();
            *deck = (0..names.len()).collect();
            deck.shuffle(&mut rand::rng());
        }
        deck.pop().unwrap()
    }
}
#[test]
fn deck_cycles_once_per_member() {
    let mut counters = Counters::default();
    let ids = ["a".into(), "b".into(), "c".into()];
    for _ in 0..4 {
        let drawn = (0..3)
            .map(|_| counters.draw("provider", &ids))
            .collect::<HashSet<_>>();
        assert_eq!(drawn.len(), 3)
    }
    assert_eq!(counters.draw("provider", &ids[..1]), 0);
}

#[test]
fn claude_discovery_only_routes_published_compatible_aliases() {
    let mut provider = crate::config::dashboard_provider(
        "openai-compatible-chat-fixture".into(),
        "synthetic".into(),
        Some((
            "edge".into(),
            "http://127.0.0.1:1/v1".into(),
            "openai-compatible".into(),
        )),
        vec!["vendor/chat".into(), "private".into()],
    )
    .unwrap()
    .unwrap();
    provider.custom_listing = vec![("vendor/chat".into(), true), ("private".into(), false)];
    let routes = Routes {
        providers: vec![provider],
        aliases: BTreeMap::new(),
        default: None,
    };
    let target = routes.target("claude/edge/vendor/chat", None).unwrap();
    assert_eq!(target.index, 0);
    assert_eq!(target.model, "vendor/chat");
    assert!(routes.target("claude/edge/private", None).is_err());
    assert!(routes.target("claude/edge/another", None).is_err());
    assert!(
        routes
            .target("claude/edge/vendor/chat", Some("other"))
            .is_err()
    );
}
