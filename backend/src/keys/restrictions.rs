use super::*;
use std::net::IpAddr;

#[derive(Clone, Default)]
pub(crate) struct Restrictions {
    pub(super) restricted: bool,
    pub(crate) blocked: Vec<String>,
    pub(super) combos: Option<Vec<String>>,
    pub(crate) proxy: Option<String>,
    pub(crate) preferred: Vec<String>,
    pub(crate) forced: Option<String>,
    catalog: Option<String>,
}
impl Restrictions {
    pub(super) fn load(key: &Value) -> Result<Self> {
        Ok(Self {
            restricted: key["modelAccessMode"] == "restricted",
            blocked: serde_json::from_value(key["blockedModels"].clone())?,
            combos: Some(serde_json::from_value(key["allowedCombos"].clone())?),
            proxy: key["proxyId"].as_str().map(String::from),
            preferred: serde_json::from_value(key["preferredConnections"].clone())?,
            forced: key["forcedModel"].as_str().map(String::from),
            catalog: key["catalogScope"].as_str().map(String::from),
        })
    }
    pub(crate) fn blocked(&self, name: &str) -> bool {
        self.blocked
            .iter()
            .any(|pattern| dashboard::matches(pattern, name))
    }
    pub(crate) fn visible(&self, combo: bool) -> bool {
        !matches!(
            (self.catalog.as_deref(), combo),
            (Some("models"), true) | (Some("combos"), false)
        )
    }
}

pub(super) fn permit(key: &Value, ip: Option<IpAddr>, path: &str) -> bool {
    if let Some(list) = key["ipAllowlist"].as_array()
        && !list.is_empty()
        && !ip.is_some_and(|ip| {
            list.iter()
                .any(|v| v.as_str().is_some_and(|s| ip_filter::matches(s, ip)))
        })
    {
        return false;
    }
    let Some(list) = key["allowedEndpoints"].as_array().filter(|a| !a.is_empty()) else {
        return true;
    };
    let path = path
        .strip_prefix("/api/v1/")
        .or_else(|| path.strip_prefix("/v1/"))
        .unwrap_or_else(|| path.trim_start_matches('/'));
    let path = path.strip_prefix("v1/").unwrap_or(path);
    let path = match path.split('/').next().unwrap_or_default() {
        "codex" => "responses",
        "api" if path == "api/chat" => "chat/completions",
        "api" if path == "api/tags" => "models",
        _ => path,
    };
    templates::SPEC["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            let prefix = entry[0].as_str().unwrap().trim_start_matches("/v1/");
            path == prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|s| s.starts_with('/'))
        })
        .is_none_or(|entry| list.contains(&entry[1]))
}
