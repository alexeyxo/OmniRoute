pub(crate) mod devices;
pub(crate) mod groups;
mod restrictions;
pub(crate) mod secret;
pub(crate) mod templates;
use super::*;
use axum::{extract::Query, http::Method};
use chrono::{Datelike, Timelike};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

#[derive(Clone)]
pub struct Policy {
    pub(crate) exclusive: bool,
    pub(crate) restrictions: restrictions::Restrictions,
    pub(crate) token_limits: bool,
    pub(crate) groups: Option<Arc<groups::Access>>,
    pub(crate) quotas: quota::Access,
    pub(crate) budget_denial: Option<billing::Denial>,
    pub billing_team: Option<String>,
    pub provider: Option<String>,
    pub id: String,
    pub name: String,
    pub connections: Vec<String>,
    pub models: Vec<String>,
    pub no_log: bool,
}
impl Policy {
    pub(crate) fn allows_combo(&self, name: &str) -> bool {
        if self.restrictions.combos.is_none() {
            return self.allows(name);
        }
        !self.restrictions.blocked(name)
            && self.groups.as_ref().is_none_or(|g| g.allows(name))
            && self
                .quotas
                .models
                .as_ref()
                .is_none_or(|models| models.iter().any(|model| model == name))
            && self.restrictions.combos.as_ref().is_some_and(|rules| {
                rules
                    .iter()
                    .any(|rule| rule == "combo/*" || combo_name(rule) == combo_name(name))
            })
    }
    pub fn allows(&self, model: &str) -> bool {
        if self.restrictions.blocked(model) {
            return false;
        }
        if self.groups.as_ref().is_some_and(|g| !g.allows(model)) {
            return false;
        }
        if let Some(names) = &self.quotas.models {
            return names.iter().any(|name| name == model);
        }
        (!self.restrictions.restricted && self.models.is_empty())
            || self
                .models
                .iter()
                .any(|pattern| dashboard::matches(pattern, model))
    }
}
fn within(value: &Value) -> bool {
    if value["enabled"] != true {
        return true;
    }
    let Some(tz) = value["tz"]
        .as_str()
        .and_then(|s| s.parse::<chrono_tz::Tz>().ok())
    else {
        return false;
    };
    let now = chrono::Utc::now().with_timezone(&tz);
    if !value["days"]
        .as_array()
        .is_some_and(|a| a.contains(&json!(now.weekday().num_days_from_sunday())))
    {
        return false;
    }
    let minutes = |key: &str| {
        chrono::NaiveTime::parse_from_str(value[key].as_str()?, "%H:%M")
            .ok()
            .map(|t| t.hour() * 60 + t.minute())
    };
    let (Some(start), Some(end)) = (minutes("from"), minutes("until")) else {
        return false;
    };
    let n = now.hour() * 60 + now.minute();
    if start > end {
        n >= start || n < end
    } else {
        n >= start && n < end
    }
}
pub(super) fn row(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let mut v = admin::row_value(r, false)?;
    for f in [
        "blockedModels",
        "allowedCombos",
        "preferredConnections",
        "ipAllowlist",
        "allowedEndpoints",
        "scopes",
        "rateLimits",
        "allowedModels",
        "allowedConnections",
        "allowedQuotas",
        "accessSchedule",
    ] {
        v[f] = match v[f].as_str() {
            Some(s) if !s.is_empty() => serde_json::from_str(s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
            _ if matches!(f, "accessSchedule" | "rateLimits") => Value::Null,
            _ if f == "allowedCombos" => json!(["combo/*"]),
            _ => json!([]),
        }
    }
    if v["allowedModels"].as_array().is_some_and(|a| !a.is_empty()) {
        v["modelAccessMode"] = json!("restricted");
    }
    for f in [
        "noLog",
        "autoResolve",
        "isBanned",
        "isActive",
        "allowUsageCommand",
        "usageLimitEnabled",
        "chaosModeEnabled",
        "compressionEnabled",
        "allowAutoCombos",
        "allowCcDiscoveryAliases",
        "disableNonPublicModels",
    ] {
        v[f] = json!(v[f] == 1 || v[f] == true)
    }
    let fields = v.as_object_mut().unwrap();
    fields.remove("keyHash");
    let prefix = fields.remove("keyPrefix").unwrap_or_default();
    let key = v["key"].as_str().unwrap_or("");
    v["key"] = if key.starts_with("enc:") {
        json!(format!(
            "{}****",
            prefix
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(8)
                .collect::<String>()
        ))
    } else if key.len() > 12 {
        json!(format!(
            "{}****{}",
            key.chars().take(8).collect::<String>(),
            key.chars()
                .skip(key.chars().count().saturating_sub(4))
                .collect::<String>()
        ))
    } else {
        json!("****")
    };
    Ok(v)
}
// Creation exposes a one-time secret. Keep the rest of the response independent
// of the set of columns present in a newly installed or upgraded database.
fn creation_view(row: &Value, token: String) -> Value {
    let mut out = json!({"key":token,"streamDefaultMode":"legacy","cacheDefaultMode":"legacy","compressionEnabled":true});
    for field in [
        "id",
        "name",
        "machineId",
        "modelAccessMode",
        "allowedModels",
        "allowedCombos",
        "allowedConnections",
        "preferredConnections",
        "noLog",
        "allowUsageCommand",
        "usageLimitEnabled",
        "dailyUsageLimitUsd",
        "weeklyUsageLimitUsd",
        "fiveHourUsageLimitUsd",
        "chaosModeEnabled",
        "expiresAt",
    ] {
        out[field] = row[field].clone();
    }
    out
}
pub fn authorize(
    db: &Connection,
    key: String,
    session: Option<String>,
    count: bool,
) -> Result<std::result::Result<Policy, StatusCode>> {
    authorize_identity(db, Identity::Secret(key), session, count, &mut None, None)
}

// This entry point accepts only the owner loaded from the persistent batch record.
// Never use it to authenticate an ID supplied by an HTTP client.
pub(super) fn batch_policy(
    db: &Connection,
    id: String,
) -> Result<std::result::Result<Policy, StatusCode>> {
    authorize_identity(db, Identity::StoredOwner(id), None, true, &mut None, None)
}
// Call only with the subject from a verified, audience-bound Cursor CLI session.
pub(crate) fn cursor_policy(
    db: &Connection,
    subject: String,
    client: (Option<std::net::IpAddr>, &str),
) -> Result<Option<Policy>> {
    let policy = authorize_identity(
        db,
        Identity::StoredOwner(subject),
        None,
        true,
        &mut None,
        Some(client),
    )?;
    // Opaque RPCs cannot be inspected for model-level policy enforcement.
    Ok(policy.ok().filter(|p| {
        !p.restrictions.restricted
            && p.models.is_empty()
            && p.restrictions.blocked.is_empty()
            && p.restrictions.forced.is_none()
            && p.restrictions.proxy.is_none()
            && p.provider.as_ref().is_none_or(|p| p == "cursor-api")
            && p.budget_denial.is_none()
            && !p.token_limits
            && p.groups.is_none()
            && p.quotas.models.is_none()
    }))
}
pub(crate) fn authorize_client(
    db: &Connection,
    key: String,
    session: Option<String>,
    count: bool,
    anthropic: bool,
    client: (Option<std::net::IpAddr>, &str),
) -> Result<Result<Policy, Response>> {
    let mut rejected = None;
    let policy = authorize_identity(
        db,
        Identity::Secret(key),
        session,
        count,
        &mut rejected,
        Some(client),
    )?;
    Ok(policy.map_err(|status| match rejected {
        Some(Rejection::Team(budget)) => teams::denied(&budget, anthropic),
        Some(Rejection::Quota(message)) => (status, Json(json!({"error":{"message":message,"type":"rate_limit_error","code":"rate_limit_exceeded"}}))).into_response(),
        None => error(status, "API key rejected or request limit reached"),
    }))
}
enum Rejection {
    Team(Value),
    Quota(&'static str),
}
enum Identity {
    Secret(String),
    StoredOwner(String),
}
fn authorize_identity(
    db: &Connection,
    identity: Identity,
    session: Option<String>,
    count: bool,
    rejected: &mut Option<Rejection>,
    client: Option<(Option<std::net::IpAddr>, &str)>,
) -> Result<std::result::Result<Policy, StatusCode>> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let v = match &identity {
        Identity::Secret(key) if key.starts_with("ork_") => {
            let result = registered::authorize(&tx, key, count, false)?;
            tx.commit()?;
            return Ok(result);
        }
        Identity::Secret(key) if key.starts_with("olx_") => {
            // Use the live parent policy only for launch and inference, never management.
            let Some((_, endpoint)) = client else {
                return Ok(Err(StatusCode::UNAUTHORIZED));
            };
            if !endpoint.starts_with("/api/launch/")
                && ![
                    "/chat/completions",
                    "/messages",
                    "/completions",
                    "/responses",
                    "/models",
                    "/embeddings",
                ]
                .iter()
                .any(|p| endpoint == format!("/v1{p}") || endpoint == format!("/api/v1{p}"))
            {
                return Ok(Err(StatusCode::FORBIDDEN));
            }
            tx.query_row("SELECT k.* FROM launch_sessions s JOIN api_keys k ON k.id=s.parent_key_id AND k.key_hash=s.parent_credential_hash WHERE k.is_active=1 AND s.secret_hash=? AND s.revoked_at IS NULL AND julianday(s.expires_at)>julianday('now') AND julianday(s.created_at)+1>julianday('now')",[secret::fingerprint(key)],row).optional()?
        }
        Identity::Secret(key) => tx
            .query_row(
                "SELECT * FROM api_keys WHERE is_active=1 AND
                 (key_hash=? OR (key_hash IS NULL AND key=? AND key NOT LIKE 'enc:%'))",
                params![secret::fingerprint(key), key],
                row,
            )
            .optional()?,
        Identity::StoredOwner(id) => {
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM api_keys WHERE id=?)",
                [id],
                |r| r.get::<_, bool>(0),
            )? {
                let result = registered::authorize(&tx, id, count, true)?;
                tx.commit()?;
                return Ok(result);
            }
            tx.query_row(
                "SELECT * FROM api_keys WHERE id=? AND is_active=1",
                [id],
                row,
            )
            .optional()?
        }
    };
    let Some(v) = v else {
        return Ok(Err(StatusCode::UNAUTHORIZED));
    };
    if v["isBanned"] == true
        || v["revokedAt"].as_str().is_some_and(|s| !s.is_empty())
        || v["expiresAt"].as_str().is_some_and(|s| {
            chrono::DateTime::parse_from_rfc3339(s).map_or(true, |t| t <= chrono::Utc::now())
        })
        || client.is_some_and(|(ip, path)| !restrictions::permit(&v, ip, path))
        || !within(&v["accessSchedule"])
    {
        return Ok(Err(StatusCode::FORBIDDEN));
    }
    let id = v["id"].as_str().unwrap().to_owned();
    let billing_team = tx.query_row("SELECT team_id FROM api_key_billing_team_history WHERE api_key_id=? AND valid_to IS NULL",[&id],|r|r.get::<_,String>(0)).optional()?;
    if count
        && let Some(team) = &billing_team
        && let Some(budget) = teams::blocked(&tx, team)?
    {
        *rejected = Some(Rejection::Team(budget));
        tx.commit()?;
        return Ok(Err(StatusCode::BAD_REQUEST));
    }
    let budget_denial = if count {
        billing::blocked(&tx, &id)?
    } else {
        None
    };
    if client.is_none() && budget_denial.is_some() {
        tx.commit()?;
        return Ok(Err(StatusCode::TOO_MANY_REQUESTS));
    }
    if count && let Some(message) = quota::key::denial(&tx, &id)? {
        *rejected = Some(Rejection::Quota(message));
        tx.commit()?;
        return Ok(Err(StatusCode::TOO_MANY_REQUESTS));
    }
    if count {
        tx.execute(
            "DELETE FROM native_requests WHERE at<=unixepoch()-86400",
            [],
        )?;
        let (minute,day,sessions,known):(u64,u64,u64,bool)=tx.query_row("SELECT count(*) FILTER(WHERE at>unixepoch()-60),count(*),count(DISTINCT session),count(*) FILTER(WHERE session=?2)>0 FROM native_requests WHERE key_id=?1",params![id,session],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        let exceeded = |field: &str, n: u64| {
            v[field]
                .as_u64()
                .is_some_and(|limit| limit > 0 && n >= limit)
        };
        if exceeded("maxRequestsPerMinute", minute)
            || exceeded("maxRequestsPerDay", day)
            || (!known && session.is_some() && exceeded("maxSessions", sessions))
        {
            return Ok(Err(StatusCode::TOO_MANY_REQUESTS));
        }
        tx.execute(
            "INSERT INTO native_requests VALUES(?,?,unixepoch())",
            params![id, session],
        )?;
    }
    let mut connections = serde_json::from_value(v["allowedConnections"].clone())?;
    let quotas = quota::access(&tx, &v, &mut connections)?;
    let groups = groups::access(&tx, &id)?;
    let token_limits = quota::tokens::enabled(&tx, &id)?;
    tx.commit()?;
    Ok(Ok(Policy {
        exclusive: v["scopes"]
            .as_array()
            .is_some_and(|s| s.iter().any(|x| x == "lease:exclusive")),
        restrictions: restrictions::Restrictions::load(&v)?,
        token_limits,
        groups,
        quotas,
        budget_denial,
        billing_team,
        provider: None,
        id,
        name: v["name"].as_str().unwrap_or_default().into(),
        no_log: v["noLog"] == true,
        connections,
        models: serde_json::from_value(v["allowedModels"].clone())?,
    }))
}
fn validate_import(v: &Value) -> std::result::Result<(), &'static str> {
    let key = v["key"].as_str().unwrap_or_default();
    if !(32..=256).contains(&key.len())
        || !key.starts_with("sk-")
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return Err("Invalid key format");
    }
    let uuid = |s: &Value| s.as_str().is_some_and(|s| uuid::Uuid::parse_str(s).is_ok());
    if v.get("id").is_some_and(|id| !uuid(id)) {
        return Err("Invalid key id");
    }
    for (field, n, limit) in [
        ("allowedConnections", 1, 100),
        ("preferredConnections", 0, 100),
        ("scopes", 0, 32),
        ("allowedModels", 0, 1000),
        ("allowedCombos", 0, 500),
    ] {
        if let Some(x) = v.get(field) {
            let Some(list) = x
                .as_array()
                .filter(|items| (n..=limit).contains(&items.len()))
            else {
                return Err("Invalid key permissions");
            };
            if list.iter().any(|x| {
                x.as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.trim() != s)
                    || (field.ends_with("Connections") && !uuid(x))
            }) {
                return Err("Invalid key permissions");
            }
        }
    }
    if let Some(allowed) = v["allowedConnections"].as_array() {
        if v["preferredConnections"]
            .as_array()
            .is_some_and(|p| p.iter().any(|id| !allowed.contains(id)))
        {
            return Err("preferredConnections must be a subset of allowedConnections");
        }
    } else if v["scopes"]
        .as_array()
        .is_some_and(|p| p.iter().any(|s| s == "lease:exclusive"))
    {
        return Err("lease:exclusive requires explicit allowedConnections");
    }
    Ok(())
}
pub async fn manage(
    State(app): State<App>,
    Query(q): Query<HashMap<String, String>>,
    method: Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    bytes: axum::body::Bytes,
) -> Response {
    let secrets = app.shared.clone().unwrap();
    let machine = app.server.as_ref().unwrap().machine.clone();
    let path = uri
        .path()
        .trim_start_matches("/api/keys")
        .trim_start_matches('/')
        .to_owned();
    let mut data = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) if v.is_object() => v,
            _ => return bad("Invalid key options"),
        }
    };
    let import = path == "import" && method == Method::POST;
    if import {
        if !auth::valid(&app, &headers) {
            return error(StatusCode::UNAUTHORIZED, "Authentication required");
        }
        if let Err(msg) = validate_import(&data) {
            return bad(msg);
        }
    }
    if path.is_empty() && method == Method::POST && data.get("policy").is_some() {
        return templates::issue(app, headers, data).await;
    }
    let explicit_access_mode = data.get("modelAccessMode").is_some();
    if method == Method::PATCH || method == Method::POST {
        if data["modelAccessMode"] == "all" {
            if data["allowedModels"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            {
                return validation::invalid(vec![
                    json!({"field":"allowedModels","message":"allowedModels must be empty when modelAccessMode is 'all'"}),
                ]);
            }
            data["allowedModels"] = json!([]);
        } else if data.get("modelAccessMode").is_none()
            && let Some(models) = data["allowedModels"].as_array()
        {
            data["modelAccessMode"] = json!(if models.is_empty() {
                "all"
            } else {
                "restricted"
            });
        }
        if let Some(scopes) = data.get_mut("scopes").and_then(Value::as_array_mut) {
            if !auth::valid(&app, &headers)
                && scopes.iter().any(|s| {
                    s.as_str()
                        .is_some_and(|v| matches!(v.trim(), "admin" | "manage"))
                })
            {
                return error(StatusCode::UNAUTHORIZED, "Authentication required");
            }
            if method == Method::POST && !scopes.contains(&json!("self:usage")) {
                scopes.push(json!("self:usage"));
            }
        } else if method == Method::POST
            && (path.is_empty() || import)
            && data.get("scopes").is_none()
        {
            data["scopes"] = json!(["self:usage"]);
        }
    }
    let reveal = env::var("ALLOW_API_KEY_REVEAL").as_deref() == Ok("true");
    app.store
        .run(move |db| {
            let tx = if import{rusqlite::Transaction::new_unchecked(db,rusqlite::TransactionBehavior::Immediate)?}else{db.unchecked_transaction()?};
            let id = path.split('/').next().unwrap_or_default();
            if path.ends_with("/reveal") {
                if !reveal {
                    return Ok(error(StatusCode::FORBIDDEN, "API key reveal disabled"));
                }
                return Ok(
                    match tx
                        .query_row("SELECT key FROM api_keys WHERE id=?", [id], |r| {
                            r.get::<_, String>(0)
                        })
                        .optional()?
                    {
                        Some(key) => ([(axum::http::header::CACHE_CONTROL,"no-store")],Json(json!({"key":secrets.decode(key)?}))).into_response(),
                        None => admin::missing(),
                    },
                );
            }
            if method == Method::GET && id.is_empty() {
                let number = |name: &str, d: u32| {
                    q.get(name).and_then(|s| s.parse::<u32>().ok()).unwrap_or(d)
                };
                let total: u64 = tx.query_row("SELECT count(*) FROM api_keys", [], |r| r.get(0))?;
                let keys = tx
                    .prepare("SELECT * FROM api_keys ORDER BY created_at DESC LIMIT ? OFFSET ?")?
                    .query_map([number("limit", u32::MAX), number("offset", 0)], row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                return Ok(
                    Json(json!({"keys":keys,"total":total,"allowKeyReveal":reveal}))
                        .into_response(),
                );
            }
            let create = method == Method::POST;
            let id = if import && data["id"].is_string(){data["id"].as_str().unwrap().to_owned()}else if create {
                uuid::Uuid::new_v4().to_string()
            } else {
                id.to_owned()
            };
            let token = if create {
                let Some(name) = data["name"]
                    .as_str()
                    .filter(|n| !n.trim().is_empty() && n.len() <= 200)
                else {
                    return Ok(bad("Name required"));
                };
                let issued=if import{
 let token=data["key"].as_str().unwrap();
 let hash=secret::fingerprint(token);
 let conflict=||error(StatusCode::CONFLICT,"API key import conflicts with an existing credential");
 if ["OMNIROUTE_API_KEY","ROUTER_API_KEY"].iter().any(|var|env::var(var).is_ok_and(|v|v.trim()==token)){return Ok(conflict())}
 let mut statement=tx.prepare("SELECT id,key_hash,key,source FROM api_keys WHERE id=? OR key_hash=? OR coalesce(key_hash,'')=''")?;
 let mut matches=statement.query(params![id,hash])?;
 while let Some(r)=matches.next()?{
 let cur=r.get::<_,String>(0)?;
 let h=r.get::<_,Option<String>>(1)?.unwrap_or_default();
 let same=if h.is_empty(){secret::fingerprint(&secrets.decode(r.get(2)?)?)==hash}else{h==hash};
 if cur==id&&same&&data.get("id").is_some()&&r.get::<_,Option<String>>(3)?.as_deref()!=Some("system"){
 let stored=tx.query_row("SELECT * FROM api_keys WHERE id=?",[&id],row)?;
 return Ok(Json(stored).into_response())
 }
 if cur==id||same{return Ok(conflict())}
 }
 secret::Issued::from_token(token.to_owned(),&secrets)?
 }else{secret::Issued::new(&machine,&secrets)?};
                tx.execute(
                    "INSERT INTO api_keys(id,name,key,machine_id,created_at,key_hash,key_prefix) VALUES(?,?,?,?,?,?,?)",
                    params![id, name, issued.encrypted, machine, chrono::Utc::now().to_rfc3339(),issued.hash,issued.prefix],
                )?;
                (!import).then_some(issued.token)
            }else{None};
            if method == Method::DELETE {
                if tx.execute("DELETE FROM api_keys WHERE id=?", [&id])? == 0 {
                    return Ok(admin::missing());
                }
                tx.execute("DELETE FROM native_requests WHERE key_id=?", [&id])?;
                tx.commit()?;
                return Ok(Json(json!({"message":"Key deleted successfully"})).into_response());
            }
            let mut changed = Vec::new();
            if create || method == Method::PATCH {
                for (field, col) in [
                    ("name", "name"),
 ("allowUsageCommand","allow_usage_command"),("usageLimitEnabled","usage_limit_enabled"),("chaosModeEnabled","chaos_mode_enabled"),("dailyUsageLimitUsd","daily_usage_limit_usd"),("weeklyUsageLimitUsd","weekly_usage_limit_usd"),("fiveHourUsageLimitUsd","five_hour_usage_limit_usd"),
                    ("modelAccessMode", "model_access_mode"),
                    ("allowedModels", "allowed_models"),
                    ("blockedModels","blocked_models"),
                    ("allowedCombos","allowed_combos"),
                    ("preferredConnections","preferred_connections"),
                    ("isBanned","is_banned"),
                    ("ipAllowlist","ip_allowlist"),
                    ("allowedEndpoints","allowed_endpoints"),
                    ("expiresAt","expires_at"),
                    ("scopes","scopes"),
                    ("allowedConnections", "allowed_connections"),
                    ("allowedQuotas", "allowed_quotas"),
                    ("accessSchedule", "access_schedule"),
                    ("isActive", "is_active"),
                    ("autoResolve", "auto_resolve"),
                    ("noLog", "no_log"),
                    ("maxSessions", "max_sessions"),
                    ("maxRequestsPerMinute", "max_requests_per_minute"),
                    ("maxRequestsPerDay", "max_requests_per_day"),
                ] {
                    let Some(value) = data.get(field) else {
                        continue;
                    };
                    if field!="modelAccessMode" || explicit_access_mode {changed.push(field);}
                    use rusqlite::types::Value as Sql;
                    let sql = match field {
                        "name" if value.as_str().is_some_and(|s| !s.trim().is_empty()) => {
                            Sql::Text(value.as_str().unwrap().into())
                        }
                        "modelAccessMode" if value=="restricted"||value=="all"=>Sql::Text(value.as_str().unwrap().to_owned()),
                        "expiresAt" if value.is_null()=>Sql::Null,
                        "expiresAt" if value.as_str().is_some_and(|s|chrono::DateTime::parse_from_rfc3339(s).is_ok())=>Sql::Text(value.as_str().unwrap().to_owned()),
                        "allowedModels" | "allowedConnections" | "allowedQuotas" | "allowedCombos" | "blockedModels" | "preferredConnections" | "scopes" | "ipAllowlist" | "allowedEndpoints"
                            if value
                                .as_array()
                                .is_some_and(|a| a.iter().all(Value::is_string)) =>
                        {
                            Sql::Text(value.to_string())
                        }
                        "accessSchedule" if value.is_null() || value.is_object() => {
                            Sql::Text(value.to_string())
                        }
                        "dailyUsageLimitUsd"|"weeklyUsageLimitUsd"|"fiveHourUsageLimitUsd" if value.is_null()=>Sql::Null,
"dailyUsageLimitUsd"|"weeklyUsageLimitUsd"|"fiveHourUsageLimitUsd" if value.as_f64().is_some_and(|x|x>=0.)=>Sql::Real(value.as_f64().unwrap()),
"allowUsageCommand"|"usageLimitEnabled"|"chaosModeEnabled"|"isActive" | "isBanned" | "autoResolve" | "noLog" if value.is_boolean() => {
                            Sql::Integer((value == true) as i64)
                        }
                        "maxSessions" | "maxRequestsPerMinute" | "maxRequestsPerDay"
                            if value.as_i64().is_some_and(|n| n >= 0) =>
                        {
                            Sql::Integer(value.as_i64().unwrap())
                        }
                        _ => return Ok(bad(format!("Invalid {field}"))),
                    };
                    tx.execute(
                        &format!("UPDATE api_keys SET {col}=? WHERE id=?"),
                        params![sql, id],
                    )?;
                }
            }
            let Some(view) = tx
                .query_row("SELECT * FROM api_keys WHERE id=?", [id], row)
                .optional()?
            else {
                return Ok(admin::missing());
            };
            tx.commit()?;
            if import{return Ok((StatusCode::CREATED,Json(view)).into_response())}
            if let Some(token)=token {
                let view=creation_view(&view,token);
                return Ok((StatusCode::CREATED,[(axum::http::header::CACHE_CONTROL,"no-store")],Json(view)).into_response());
            }
            if method==Method::PATCH {
                let mut response=json!({"message":"API key settings updated successfully"});
                for field in changed {
                    response[field]=view[field].clone();
                }
                return Ok(Json(response).into_response())
            }
            let mut view=view;
            for k in ["revokedAt","lastUsedAt","throttleDelayMs","dailyUsageLimitUsd","weeklyUsageLimitUsd","fiveHourUsageLimitUsd","compressionEngines","maxRequestsPerDay","maxRequestsPerMinute","proxyId","forcedModel","sharedQuotaProviders"] {
                view.as_object_mut().unwrap().entry(k).or_insert(Value::Null);
            }
            for (k,fallback) in [("streamDefaultMode","legacy"),("cacheDefaultMode","legacy"),("codexServiceMode","inherit"),("catalogScope","all"),("anthropicRateLimitHeaders","forward")]{
                view.as_object_mut().unwrap().entry(k).or_insert(json!(fallback));
            }
            if view["ipAllowlist"]==json!([]){view["ipAllowlist"]=Value::Null;}
            Ok(([(axum::http::header::CACHE_CONTROL,"no-store")],Json(view)).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

pub(crate) fn combo_name(name: &str) -> &str {
    let trimmed = name.trim();
    trimmed
        .strip_prefix("combo/")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
}

/// Bind an authenticated Telegram chat to its own stored policy. A disabled
/// binding must remain disabled, even after a restart or concurrent delivery.
pub(crate) fn telegram(
    db: &Connection,
    secrets: &Secrets,
    machine: &str,
    user: i64,
) -> Result<Result<Policy, Response>> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let name = format!("telegram:{user}");
    let key = match tx
        .query_row(
            "SELECT key FROM api_keys WHERE name=? ORDER BY created_at,id LIMIT 1",
            [&name],
            |r| r.get(0),
        )
        .optional()?
    {
        Some(value) => secrets.decode(value)?,
        None => {
            let issued = secret::Issued::new(machine, secrets)?;
            tx.execute("INSERT INTO api_keys(id,name,key,machine_id,created_at,key_hash,key_prefix,scopes) VALUES(?,?,?,?,?,?,?,?)",
 params![uuid::Uuid::new_v4().to_string(),name,issued.encrypted,machine,chrono::Utc::now().to_rfc3339(),issued.hash,issued.prefix,"[\"self:usage\"]"])?;
            issued.token
        }
    };
    tx.commit()?;
    authorize_client(db, key, None, true, false, (None, "/v1/chat/completions"))
}
