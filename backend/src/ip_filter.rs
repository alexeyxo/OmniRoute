use super::*;
use chrono::{DateTime, Utc};
use ipnet::IpNet;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

#[derive(Clone, Default)]
pub struct Filter {
    enabled: bool,
    whitelist_mode: bool,
    whitelist: BTreeSet<String>,
    blacklist: BTreeSet<String>,
    bans: BTreeMap<IpAddr, (DateTime<Utc>, String)>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Ban {
    ip: IpAddr,
    duration_ms: Option<i64>,
    reason: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Patch {
    enabled: Option<bool>,
    mode: Option<String>,
    blacklist: Option<BTreeSet<String>>,
    whitelist: Option<BTreeSet<String>>,
    add_blacklist: Option<String>,
    remove_blacklist: Option<String>,
    add_whitelist: Option<String>,
    remove_whitelist: Option<String>,
    temp_ban: Option<Ban>,
    remove_ban: Option<IpAddr>,
}

pub(crate) fn matches(entry: &str, ip: IpAddr) -> bool {
    if let Ok(net) = entry.parse::<IpNet>() {
        return net.contains(&ip);
    }
    if let Ok(single) = entry.parse::<IpAddr>() {
        return single.to_canonical() == ip;
    }
    let IpAddr::V4(v4) = ip else { return false };
    entry.split('.').count() == 4
        && entry
            .split('.')
            .zip(v4.octets())
            .all(|(s, n)| s == "*" || s.parse::<u8>() == Ok(n))
}
fn valid(entry: &str) -> bool {
    entry.parse::<IpNet>().is_ok()
        || entry.parse::<IpAddr>().is_ok()
        || (entry.contains('*')
            && entry.split('.').count() == 4
            && entry
                .split('.')
                .all(|s| s == "*" || s.parse::<u8>().is_ok()))
}
impl Filter {
    pub fn allows(&self, client: Option<IpAddr>) -> bool {
        if !self.enabled {
            return true;
        }
        let Some(ip) = client else { return false };
        if self
            .bans
            .get(&ip)
            .is_some_and(|(until, _)| *until > Utc::now())
        {
            return false;
        }
        if self.whitelist_mode {
            self.whitelist.iter().any(|e| matches(e, ip))
        } else {
            !self.blacklist.iter().any(|e| matches(e, ip))
        }
    }
    fn view(&self) -> Value {
        let now = Utc::now();
        let bans=self.bans.iter().filter(|(_, (end,_))|*end>now).map(|(ip,(end,reason))|json!({"ip":ip,"reason":reason,"until":end.to_rfc3339(),"remainingMs":(*end-now).num_milliseconds()})).collect::<Vec<_>>();
        json!({"enabled":self.enabled,"mode":if self.whitelist_mode{"whitelist"}else{"blacklist"},"blacklist":self.blacklist,"whitelist":self.whitelist,"tempBans":bans})
    }
    fn apply(&mut self, p: Patch) -> Result<()> {
        if let Some(enabled) = p.enabled {
            self.enabled = enabled
        }
        if let Some(mode) = p.mode {
            ensure!(
                mode == "blacklist" || mode == "whitelist",
                "Invalid filter mode"
            );
            self.whitelist_mode = mode == "whitelist"
        }
        for (list, replace, add, remove) in [
            (
                &mut self.blacklist,
                p.blacklist,
                p.add_blacklist,
                p.remove_blacklist,
            ),
            (
                &mut self.whitelist,
                p.whitelist,
                p.add_whitelist,
                p.remove_whitelist,
            ),
        ] {
            if let Some(set) = replace {
                *list = set
            }
            if let Some(entry) = add {
                list.insert(entry);
            }
            if let Some(entry) = remove {
                list.remove(&entry);
            }
            ensure!(
                list.len() <= 10000 && list.iter().all(|e| valid(e)),
                "Invalid IP list"
            );
        }
        let now = Utc::now();
        self.bans.retain(|_, (until, _)| *until > now);
        if let Some(ban) = p.temp_ban {
            let ms = ban.duration_ms.unwrap_or(3600000);
            let reason = ban.reason.unwrap_or_else(|| "Manual ban".into());
            ensure!(
                ms > 0 && reason.chars().count() <= 200,
                "Invalid temporary ban"
            );
            let until = chrono::Duration::try_milliseconds(ms)
                .and_then(|d| now.checked_add_signed(d))
                .ok_or_else(|| anyhow::anyhow!("Invalid duration"))?;
            self.bans.insert(ban.ip.to_canonical(), (until, reason));
        }
        if let Some(ip) = p.remove_ban {
            self.bans.remove(&ip.to_canonical());
        }
        Ok(())
    }
}
pub async fn read(State(app): State<App>) -> Json<Value> {
    Json(app.server.as_ref().unwrap().filter.read().await.view())
}
pub async fn update(State(app): State<App>, Json(data): Json<Value>) -> Response {
    if !data.as_object().is_some_and(|s| !s.is_empty()) {
        return bad("Expected filter options");
    }
    let Ok(p) = serde_json::from_value(data) else {
        return bad("Invalid filter options");
    };
    let mut filter = app.server.as_ref().unwrap().filter.write().await;
    let mut next = filter.clone();
    if let Err(e) = next.apply(p) {
        return bad(e);
    }
    *filter = next;
    Json(filter.view()).into_response()
}
