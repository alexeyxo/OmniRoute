use super::*;
use builder::{CATALOG, Models};

pub(super) struct Candidate {
    pub(super) model: String,
    allowed: Vec<String>,
    connection: Value,
    exclusion: Value,
    context: u64,
    output: u64,
    health: f64,
    family_only: bool,
    provider: String,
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
    pub(super) fn score(&self, pack: &Value, resolved: bool) -> f64 {
        let health = self.health;
        let reasoning = resolved && self.reasoning;
        let thinking = resolved && self.thinking;
        let vision = resolved && self.vision;
        let w = |key: &str| pack[key].as_f64().unwrap_or_default();
        let mut score = 0.;
        if reasoning || thinking {
            score += w("taskFit") * 0.6;
        }
        if vision {
            score += w("taskFit") * 0.3;
        }
        let count = reasoning as u8 + thinking as u8 + vision as u8;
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
fn compatible(provider: &str) -> bool {
    static IDS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"(?i)^(?:openai-compatible-(?:chat|responses)-|anthropic-compatible-(?:cc-)?)[a-z0-9_.-]+$"
    ).unwrap()
    });
    IDS.is_match(provider)
}

fn expires_at(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if let Ok(n) = raw.parse::<i64>()
        && n > 0
    {
        return Some(if n < 10_000_000_000 { n * 1000 } else { n });
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

pub(super) struct Pool {
    candidates: Vec<Candidate>,
    plans: HashSet<String>,
    verified: HashSet<String>,
}
fn verified_headroom(db: &Connection, provider: &str, connection: &str) -> Result<bool> {
    // Every current quota window must be fresh and above the exit cutoff.
    Ok(db.query_row(
        "WITH latest AS (
        SELECT *,ROW_NUMBER() OVER(PARTITION BY window_key ORDER BY created_at DESC,id DESC) AS n
        FROM quota_snapshots WHERE provider=? AND connection_id=?)
        SELECT coalesce(min(CASE WHEN is_exhausted=0 AND remaining_percentage>2
            AND unixepoch(created_at) BETWEEN unixepoch('now')-180 AND unixepoch('now')
            AND (next_reset_at IS NULL OR unixepoch(next_reset_at)>unixepoch('now'))
            THEN 1 ELSE 0 END),0) FROM latest WHERE n=1",
        [provider, connection],
        |row| row.get(0),
    )?)
}
impl Pool {
    pub(super) fn load(db: &Connection) -> Result<Self> {
        let breakers = db
            .prepare("SELECT name,state FROM domain_circuit_breakers")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        let health = |p: &str| match breakers.get(p).map(String::as_str) {
            Some("OPEN") => 0.,
            None | Some("CLOSED") => 1.,
            _ => 0.5,
        };
        let models = Models::load(db)?;
        let settings = dashboard::values(db, "settings")?;
        let blocked = |p: &str| {
            settings.get("blockedProviders").is_some_and(|v| {
                items(v)
                    .iter()
                    .any(|x| x == p || *x == CATALOG["providers"][p]["alias"])
            })
        };
        let mut stmt = db.prepare(
            "SELECT provider,id,default_model,auth_type,
                    length(trim(coalesce(api_key,'')))>0, length(trim(coalesce(access_token,'')))>0,
                    token_expires_at,expires_at
             FROM provider_connections WHERE is_active=1 ORDER BY priority,id",
        )?;
        let now = Utc::now().timestamp_millis();
        let mut rows = stmt.query([])?;
        let mut result: Vec<Candidate> = vec![];
        let mut configured = HashSet::new();
        let mut plans = HashSet::new();
        let mut verified = HashSet::new();
        let mut seen = BTreeMap::<String, usize>::new();
        while let Some(row) = rows.next()? {
            let p = row.get_ref(0)?.as_str()?;
            if blocked(p) {
                continue;
            }
            let expiry = [6, 7]
                .iter()
                .find_map(|i| expires_at(row.get_ref(*i).ok()?.as_str().ok()?));
            let oauth = row.get::<_, bool>(5)? && expiry.is_none_or(|t| t > now);
            if !row.get::<_, bool>(4)? && !oauth && !compatible(p) {
                continue;
            }
            configured.insert(p.to_owned());
            let connection = row.get_ref(1)?.as_str()?;
            let auth = row.get_ref(3)?.as_str().unwrap_or_default();
            if let Some(entry) = items(&CATALOG["auto"]["billing"]).iter().find(|v| {
                v["provider"] == p && v["authType"] == auth && v["billing"] == "subscription"
            }) {
                plans.insert(connection.to_owned());
                if entry["overage"] == "hard-stop" && verified_headroom(db, p, connection)? {
                    verified.insert(connection.to_owned());
                }
            }
            let key = format!("{p}:{connection}");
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
                if models.hidden(p, id, "chat") {
                    continue;
                }
                if let Some(idx) = seen.get(&model) {
                    let ids = &mut result[*idx].allowed;
                    if !ids.iter().any(|id| id == connection) {
                        ids.push(connection.to_owned());
                    }
                    continue;
                }
                seen.insert(model.clone(), result.len());
                let caps = &CATALOG["capabilities"][id];
                let c = Candidate {
                    provider: p.to_owned(),
                    model,
                    allowed: vec![connection.to_owned()],
                    connection: Value::Null,
                    exclusion: Value::Null,
                    context: caps[0].as_u64().unwrap_or(128000),
                    output: caps[1].as_u64().unwrap_or_default(),
                    health: health(p),
                    family_only: false,
                    reasoning: caps[3].as_bool().unwrap_or(true),
                    thinking: caps[2] == true,
                    vision: caps[4] == true,
                    tier: caps[5].as_str().unwrap_or("premium").to_owned(),
                };
                result.push(c);
            }
        }
        for kind in ["regular", "families"] {
            for row in items(&CATALOG["auto"][kind]) {
                let p = row[0].as_str().unwrap();
                let id = row[1].as_str().unwrap();
                let model = row[2].as_str().unwrap().to_owned();
                if configured.contains(p)
                    || blocked(p)
                    || models.hidden(p, id, "chat")
                    || seen.contains_key(&model)
                {
                    continue;
                }
                seen.insert(model.clone(), result.len());
                result.push(Candidate {
                    provider: p.to_owned(),
                    model,
                    allowed: vec![],
                    connection: row[9].clone(),
                    exclusion: row[10].clone(),
                    context: row[7].as_u64().unwrap_or_default(),
                    output: row[8].as_u64().unwrap_or_default(),
                    health: health(p),
                    family_only: kind == "families",
                    reasoning: row[3] == true,
                    thinking: row[4] == true,
                    vision: row[5] == true,
                    tier: row[6].as_str().unwrap().to_owned(),
                });
            }
        }
        Ok(Self {
            candidates: result,
            verified,
            plans,
        })
    }
    fn available(&self, spec: &Value) -> impl Iterator<Item = &Candidate> {
        let family = spec["family"].is_string();
        self.candidates
            .iter()
            .filter(move |c| family || !c.family_only)
    }
    pub(super) fn select(&self, spec: &Value) -> Vec<&Candidate> {
        let mut selected: Vec<_> = self
            .available(spec)
            .filter(|c| c.matches(spec, &c.provider, &c.model))
            .collect();
        if spec["tier"] == "subscription" {
            selected.retain(|c| c.allowed.iter().any(|id| self.verified.contains(id)));
        } else if spec["tier"] == "thrifty" {
            selected.sort_by_key(|c| {
                if c.allowed.iter().any(|id| self.plans.contains(id)) {
                    0
                } else if c.connection == "noauth" {
                    1
                } else {
                    match c.tier.as_str() {
                        "free" => 2,
                        "cheap" => 3,
                        _ => 4,
                    }
                }
            });
        }
        selected
    }
}

pub(super) fn limit_chaos(pool: &mut Vec<&Candidate>, spec: &Value) {
    if spec["variant"] != "chaos" {
        return;
    }
    let mut seen = HashSet::new();
    pool.retain(|c| seen.insert(c.provider.as_str()));
    let max = std::env::var("OMNIROUTE_CHAOS_MAX_PANEL")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(5);
    pool.truncate(max.min(10));
}

impl Pool {
    fn render(&self, id: &str, spec: &Value, listing: Option<&Value>) -> Option<Value> {
        let mut candidates = self.select(spec);
        if listing.is_some() && candidates.is_empty() {
            return None;
        }
        let mut seen = HashSet::new();
        let providers: Vec<_> = candidates
            .iter()
            .map(|c| c.provider.as_str())
            .filter(|p| seen.insert(*p))
            .collect();
        let context = candidates
            .iter()
            .map(|c| c.context)
            .max()
            .filter(|n| *n > 0)
            .unwrap_or(128000);
        let output = candidates
            .iter()
            .map(|c| c.output)
            .max()
            .filter(|n| *n > 0)
            .unwrap_or(8192);
        let variant = spec["variant"].as_str().unwrap_or("default");
        let empty = self.available(spec).next().is_none();
        let pack = if empty {
            "default"
        } else {
            spec["pack"].as_str().unwrap_or("default")
        };
        let weights = &CATALOG["auto"]["weights"][pack];
        let exploration = match variant {
            "smart" if !empty => 0.1,
            "chaos" if !empty => 0.,
            _ => 0.05,
        };
        let mut config = json!({"auto":{"candidatePool":providers,"weights":weights,"explorationRate":exploration,"routerStrategy":"lkgp"}});
        match spec["tier"].as_str() {
            Some("subscription") => config["auto"]["failClosedWhenEmpty"] = json!(true),
            Some("thrifty") => config["auto"]["preserveRungOrder"] = json!(true),
            _ => (),
        }
        let mut response = json!({"id":id,"type":"auto","context_length":context,"max_output_tokens":output,"config":config});
        limit_chaos(&mut candidates, spec);
        if !empty && variant == "chaos" {
            let mut tuning = json!({});
            for (key, env) in [
                ("panelHardTimeoutMs", "OMNIROUTE_CHAOS_PANEL_TIMEOUT_MS"),
                ("minPanel", "OMNIROUTE_CHAOS_MIN_PANEL"),
            ] {
                if let Some(n) = std::env::var(env)
                    .ok()
                    .and_then(|v| v.parse::<i64>().ok())
                    .filter(|n| *n != 0)
                {
                    tuning[key] = json!(n);
                }
            }
            response["config"]["chaos"] =
                json!({"enabled":true,"panelSize":candidates.len(),"tuning":tuning});
            if let Some(c) = candidates.first() {
                response["config"]["chaos"]["judgeModel"] = json!(c.model);
            }
        }
        if let Some(entry) = listing {
            for field in ["name", "kind", "variant"] {
                response[field] = entry[field].clone();
            }
            response["isHidden"] = json!(false);
            response["candidatePool"] = json!(providers);
            response["candidateCount"] = json!(providers.len());
        } else {
            // The single-ID adapter resolves capabilities for filtering and
            // advertised limits, but scores without the builder's enrichment.
            let models = candidates
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let mut step = json!({
                        "id":format!("virtual-auto-{variant}-{}-{}",i+1,c.provider),
                        "kind":"model",
                        "model":c.model,
                        "providerId":c.provider,
                        "connectionId":c.connection,
                        "weight":c.score(weights,false),
                        "label":c.provider
                    });
                    if !c.allowed.is_empty() {
                        let ids: Vec<_> = c
                            .allowed
                            .iter()
                            .filter(|id| {
                                spec["tier"] != "subscription" || self.verified.contains(*id)
                            })
                            .collect();
                        step["allowedConnectionIds"] = json!(ids);
                    }
                    if !c.exclusion.is_null() {
                        step["freeAccessExclusion"] = c.exclusion.clone();
                    }
                    step
                })
                .collect::<Vec<_>>();
            response["name"] = json!(id);
            response["strategy"] = json!("auto");
            response["isActive"] = json!(true);
            response["candidateCount"] = json!(models.len());
            response["models"] = Value::Array(models);
        }
        Some(response)
    }
}
pub(super) async fn get_auto(State(app): State<App>, Query(query): Query<Params>) -> Response {
    if app.server.is_none() {
        return unsupported();
    }
    let id = query.get("id").map(|v| v.trim().to_owned());
    let single = id.is_some();
    let result = app
        .store
        .run(move |db| {
            let auto = &CATALOG["auto"];
            if let Some(id) = id {
                if id != "auto" && !id.starts_with("auto/") {
                    return Ok(reply(
                        400,
                        json!({"error":format!("Not an auto combo id: \"{id}\"")}),
                    ));
                }
                let spec = &auto["materialized"][&id];
                if spec.is_null() {
                    return Ok(reply(
                        404,
                        json!({"error":format!("Unknown auto combo: \"{id}\"")}),
                    ));
                }
                return Ok(reply(
                    200,
                    Pool::load(db)?.render(&id, spec, None).unwrap_or_default(),
                ));
            }
            let pool = Pool::load(db)?;
            let combos: Vec<_> = items(&auto["listing"])
                .iter()
                .filter_map(|v| pool.render(v["id"].as_str()?, &v["spec"], Some(v)))
                .collect();
            Ok(reply(200, json!({"combos":combos})))
        })
        .await;
    result.unwrap_or_else(|e| {
        if single {
            internal(e)
        } else {
            reply(200, json!({"combos":[]}))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subscription_needs_headroom_in_every_current_window() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("../../../schema/013_quota_snapshots.sql"))?;
        let usable = || verified_headroom(&db, "claude", "test");
        let record = |window: &str, remaining: f64, age: &str, reset: &str| {
            db.execute(
            "INSERT INTO quota_snapshots(provider,connection_id,window_key,remaining_percentage,created_at,next_reset_at)
             VALUES('claude','test',?1,?2,datetime('now',?3),datetime('now',?4))",params![window,remaining,age,reset])
        };
        assert!(!usable()?);
        record("daily", 55., "-4 minutes", "+1 hour")?;
        assert!(!usable()?);
        record("daily", 55., "-1 minute", "+1 hour")?;
        assert!(usable()?);
        record("weekly", 2., "-1 minute", "+1 hour")?;
        assert!(!usable()?);
        record("weekly", 80., "-1 second", "-1 second")?;
        assert!(!usable()?);
        record("weekly", 80., "+0 seconds", "+1 day")?;
        assert!(usable()?);
        Ok(())
    }
}
