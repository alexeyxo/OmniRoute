use crate::routing::Combo;
use anyhow::{Context, Result, bail, ensure};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Url;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    env,
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    providers: BTreeMap<String, ProviderConfig>,
    pub default_provider: Option<String>,
    pub combos: Vec<Combo>,
    pub aliases: BTreeMap<String, String>,
    pub database: Option<String>,
    pub timeout_seconds: Option<u64>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProviderConfig {
    base_url: Option<String>,
    key_env: Option<String>,
    format: Option<Format>,
    alias: Option<String>,
    models: Vec<String>,
}

#[derive(Default, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Openai,
    Anthropic,
}

#[derive(Default, Deserialize, Clone)]
#[serde(default)]
pub struct Model {
    pub context: Option<u64>,
    pub omit: Vec<String>,
    pub r#type: Option<String>,
    pub dimensions: Option<u64>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct RegistryEntry {
    alias: String,
    base: String,
    format: Format,
    api_key_header: bool,
    headers: BTreeMap<String, String>,
    models: BTreeMap<String, Model>,
}
#[derive(Clone)]
pub struct Provider {
    pub compat: BTreeMap<String, serde_json::Value>,
    pub openrouter_preset: Option<String>,
    pub kiro_profile: Option<String>,
    pub chat_path: Option<String>,
    pub models_path: Option<String>,
    pub responses_only: bool,
    pub paced: bool,
    pub custom_listing: Vec<(String, bool)>,
    pub max_concurrent: Option<i64>,
    pub limit_overrides: serde_json::Value,
    pub connection: Option<String>,
    pub id: String,
    pub alias: String,
    pub base: String,
    pub format: Format,
    pub headers: HeaderMap,
    pub models: BTreeMap<String, Model>,
}
pub fn valid_path(path: &str) -> bool {
    path.trim_start_matches('/')
        .split('/')
        .all(|s| valid_name(s) && !matches!(s, "." | ".."))
}
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}
fn key_name(id: &str) -> String {
    format!("{}_API_KEY", id.to_ascii_uppercase().replace('-', "_"))
}

impl Config {
    pub fn providers(&mut self, auto: bool) -> Result<Vec<Provider>> {
        let mut registry: BTreeMap<String, RegistryEntry> =
            serde_json::from_str(include_str!("../assets/registry.json"))?;
        if auto {
            for id in registry.keys() {
                if env::var(key_name(id)).is_ok_and(|k| !k.trim().is_empty()) {
                    self.providers.entry(id.clone()).or_default();
                }
            }
        }
        let mut names = HashSet::new();
        let mut providers = Vec::new();
        for (id, settings) in std::mem::take(&mut self.providers) {
            let builtin = registry.contains_key(&id);
            let mut entry = registry.remove(&id).unwrap_or_default();
            let alias = settings
                .alias
                .unwrap_or_else(|| if builtin { entry.alias } else { id.clone() });
            ensure!(
                valid_name(&id)
                    && valid_name(&alias)
                    && names.insert(id.clone())
                    && (alias == id || names.insert(alias.clone())),
                "Invalid or duplicate provider name: {id}"
            );
            let custom = settings.base_url.is_some();
            let base = settings
                .base_url
                .unwrap_or(entry.base)
                .trim_end_matches('/')
                .to_owned();
            let url = Url::parse(&base).with_context(|| format!("Invalid base_url for {id}"))?;
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "Invalid base_url for {id}"
            );
            let format = settings.format.unwrap_or(entry.format);
            let mut headers = HeaderMap::new();
            if !custom {
                ensure!(format == entry.format, "format override needs base_url");
                for (name, value) in entry.headers {
                    headers.insert(
                        HeaderName::from_bytes(name.as_bytes())?,
                        HeaderValue::from_str(&value)?,
                    );
                }
            }
            if format == Format::Anthropic {
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
            // Never send an implicitly discovered credential to an overridden endpoint.
            if let Some(var) = settings
                .key_env
                .or_else(|| (!custom).then(|| key_name(&id)))
            {
                ensure!(valid_name(&var), "Invalid environment variable for {id}");
                let key = env::var(&var).with_context(|| format!("Missing {var}"))?;
                ensure!(!key.trim().is_empty(), "Empty {var}");
                let (header, value) =
                    if format == Format::Anthropic && (custom || entry.api_key_header) {
                        ("x-api-key", key)
                    } else {
                        ("authorization", format!("Bearer {key}"))
                    };
                let mut value = HeaderValue::from_str(&value)?;
                value.set_sensitive(true);
                headers.insert(header, value);
            }
            for model in settings.models {
                ensure!(!model.trim().is_empty(), "Empty model in {id}");
                entry.models.entry(model).or_default();
            }
            providers.push(Provider {
                compat: BTreeMap::new(),
                openrouter_preset: None,
                kiro_profile: None,
                chat_path: None,
                models_path: None,
                responses_only: false,
                paced: false,
                custom_listing: Vec::new(),
                max_concurrent: None,
                limit_overrides: serde_json::Value::Null,
                connection: None,
                id,
                alias,
                base,
                headers,
                format,
                models: entry.models,
            });
        }
        if let Some(id) = &self.default_provider
            && !names.contains(id)
        {
            bail!("Unknown default_provider: {id}")
        }
        Ok(providers)
    }
}

pub fn dashboard_provider(
    id: String,
    key: String,
    node: Option<(String, String, String)>,
    models: Vec<String>,
) -> Result<Option<Provider>> {
    let registry = registry();
    let (alias, base, format, api_key_header) = if let Some((alias, base, kind)) = node {
        let anthropic = kind == "anthropic-compatible";
        if !anthropic && kind != "openai-compatible" {
            return Ok(None);
        }
        (
            alias,
            base.trim_end_matches('/').to_string(),
            if anthropic {
                Format::Anthropic
            } else {
                Format::Openai
            },
            anthropic,
        )
    } else if let Some(entry) = registry.get(&id) {
        (
            entry.alias.clone(),
            entry.base.clone(),
            entry.format,
            entry.api_key_header,
        )
    } else {
        return Ok(None);
    };
    let mut headers = HeaderMap::new();
    let mut catalog = BTreeMap::new();
    if let Some(entry) = registry.get(&id) {
        for (name, value) in &entry.headers {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes())?,
                HeaderValue::from_str(value)?,
            );
        }
        catalog = entry.models.clone();
    }
    if format == Format::Anthropic {
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    }
    if !key.is_empty() {
        let (name, secret) = if api_key_header {
            ("x-api-key", key)
        } else {
            ("authorization", format!("Bearer {key}"))
        };
        let mut value = HeaderValue::from_str(&secret)?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    for name in models {
        catalog.entry(name).or_default();
    }
    Ok(Some(Provider {
        compat: BTreeMap::new(),
        openrouter_preset: None,
        kiro_profile: None,
        chat_path: None,
        models_path: None,
        responses_only: false,
        paced: false,
        custom_listing: Vec::new(),
        max_concurrent: None,
        limit_overrides: serde_json::Value::Null,
        connection: None,
        id,
        alias,
        base,
        format,
        headers,
        models: catalog,
    }))
}

pub fn registered_name(id: &str) -> bool {
    known_provider(id) || registry().values().any(|entry| entry.alias == id)
}
pub fn known_provider(id: &str) -> bool {
    registry().contains_key(id)
}
pub fn catalog_count() -> usize {
    registry().len()
}
fn registry() -> &'static BTreeMap<String, RegistryEntry> {
    static ENTRIES: std::sync::OnceLock<BTreeMap<String, RegistryEntry>> =
        std::sync::OnceLock::new();
    ENTRIES.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/registry.json"))
            .expect("embedded provider registry")
    })
}
