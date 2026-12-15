use super::*;
use anyhow::Context;
use rusqlite::OptionalExtension;
use std::sync::LazyLock;

static DEFAULTS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/settings-defaults.json"))
        .expect("release settings defaults")
});
const PROTECTED: [&str; 8] = [
    "semanticCacheEmbeddingApiKey",
    "semanticCacheRedisUrl",
    "oidcClientSecret",
    "entraGraphClientSecret",
    "skillsmpApiKey",
    "cliproxyapi_api_key",
    "qdrantApiKey",
    "ngrokAuthToken",
];
const MASK: &str = "********";
const REVISION: &str = "_settingsRevision";

fn private(key: &str) -> bool {
    key.starts_with('_')
        || matches!(
            key,
            "password"
                | "sessionsValidAfter"
                | "revokedDashboardSessions"
                | "dashboardMfa"
                | "mfaEnabled"
                | "mfaSecret"
                | "backupCodeHashes"
                | "mfaBackupCodes"
        )
}
pub(super) fn revision(settings: &Map) -> u64 {
    settings
        .get(REVISION)
        .and_then(Value::as_u64)
        .unwrap_or_default()
}

pub(super) fn prepare(data: &mut Map, headers: &axum::http::HeaderMap) -> Option<u64> {
    let expected = data.remove("expectedRevision");
    data.retain(|k, v| {
        (k == "password" || !private(k))
            && !(PROTECTED.contains(&k.as_str()) && v == MASK)
            && !matches!(
                k.as_str(),
                "settingsRevision"
                    | "machineId"
                    | "hasPassword"
                    | "runtimePorts"
                    | "apiPort"
                    | "dashboardPort"
                    | "radarEnabled"
                    | "radarAdminUrl"
                    | "cloudConfigured"
                    | "cloudUrl"
            )
    });
    headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let s = v.trim();
            s.strip_prefix("W/")
                .unwrap_or(s)
                .trim_matches('"')
                .parse()
                .ok()
        })
        .or_else(|| expected.and_then(|v| v.as_u64()))
}

pub(super) fn write(tx: &Connection, state: &App, old: &mut Map, mut data: Map) -> Result<()> {
    for (key, value) in &mut data {
        if matches!(key.as_str(), "oidcClientSecret" | "entraGraphClientSecret")
            && let Some(text) = value.as_str().filter(|v| !v.is_empty())
        {
            *value = json!(state.shared.as_ref().unwrap().encode(text)?);
        }
        put(tx, "settings", key, value)?;
    }
    let next = json!(
        revision(old)
            .checked_add(1)
            .context("settings revision overflow")?
    );
    put(tx, "settings", REVISION, &next)?;
    old.insert(REVISION.into(), next);
    old.extend(data);
    Ok(())
}
fn reply(v: Value, revision: u64, status: StatusCode) -> Response {
    (status, [(header::ETAG, revision.to_string())], Json(v)).into_response()
}
pub(super) fn conflict(current: u64) -> Response {
    reply(
        json!({"error":{"code":"SETTINGS_REVISION_CONFLICT","message":"Settings changed since this snapshot; refresh and retry","currentRevision":current}}),
        current,
        StatusCode::CONFLICT,
    )
}

pub(super) fn login(
    db: &Connection,
    stored: &Map,
    authenticated: bool,
    local: bool,
) -> Result<Response> {
    let (_, mode, reason) = auth::passkeys::modes(db, stored)?;
    let enabled = |k: &str| stored.get(k) == Some(&Value::Bool(true));
    Ok(Json(json!({"authenticated":authenticated,"requireLogin":env::var("OMNIROUTE_CONTAINER").as_deref()==Ok("1")||stored.get("requireLogin")!=Some(&Value::Bool(false)),
        "hasPassword":has_password(stored),"setupComplete":enabled("setupComplete"),"nodeVersion":"","nodeCompatible":true,
        "oidcEnabled":enabled("oidcEnabled"),"oidcDisablePasswordLogin":reason==Some("oidc"),
        "passkeyAvailable":auth::passkeys::available(db,mode)?,"passwordLoginAllowed":mode!="only"||local})).into_response())
}

// A request-scoped projection, never shared between requests or sessions.
// Only masked output leaves the database worker.
#[derive(Clone)]
pub(super) struct View {
    data: std::sync::Arc<Value>,
    revision: u64,
}
impl IntoResponse for View {
    fn into_response(self) -> Response {
        (
            StatusCode::OK,
            [(header::ETAG, self.revision.to_string())],
            Json(self.data.as_ref()),
        )
            .into_response()
    }
}

pub(super) fn render(
    db: &Connection,
    mut stored: Map,
    server: &bootstrap::Server,
    read: bool,
) -> Result<View> {
    let has = has_password(&stored);
    let version = revision(&stored);
    stored.retain(|k, _| !private(k));
    let mut result = DEFAULTS.clone();
    let object = result.as_object_mut().unwrap();
    let mut stmt =
        db.prepare_cached("SELECT key,value FROM key_value WHERE namespace='databaseSettings'")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key = row.get::<_, String>(0)?;
        if object.contains_key(&key) && !stored.contains_key(&key) {
            let raw = row.get::<_, String>(1)?;
            object.insert(
                key,
                serde_json::from_str(&raw).unwrap_or(Value::String(raw)),
            );
        }
    }
    if !stored.contains_key("sessionAffinityTtlMs")
        && let Some(v) = stored
            .get("codexSessionAffinityTtlMs")
            .filter(|v| v.is_number())
    {
        object.insert("sessionAffinityTtlMs".into(), v.clone());
    }
    object.extend(stored);
    for key in PROTECTED {
        if let Some(value) = object.get_mut(key)
            && !value.is_null()
            && value != false
            && value != ""
        {
            *value = json!(MASK);
        }
    }
    let mode = result["antigravityCreditsMode"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| env::var("ANTIGRAVITY_CREDITS").ok())
        .unwrap_or_default();
    result["antigravityCreditsMode"] = json!(match mode.trim().to_lowercase().as_str() {
        "retry" => "retry",
        "always" => "always",
        _ => "off",
    });
    result["settingsRevision"] = json!(version);
    if read {
        let cloud = cloud_sync::base();
        result["cloudConfigured"] = cloud.is_some().into();
        result["cloudUrl"] = json!(cloud);
        result["hasPassword"] = json!(has);
        result["machineId"] = json!(server.machine);
        result["apiPort"] = server.port.into();
        result["dashboardPort"] = server.port.into();
        result["runtimePorts"] = json!({"port":server.port,"apiPort":server.port,"dashboardPort":server.port,"apiPortExplicit":env::var("API_PORT").is_ok(),"dashboardPortExplicit":env::var("DASHBOARD_PORT").is_ok()});
        let radar:Option<String>=db.prepare_cached("SELECT value FROM key_value WHERE namespace='feature_flags' AND key='RADAR_ENABLED'")?.query_row([],|r|r.get(0)).optional()?;
        result["radarEnabled"] = json!(radar.map_or_else(
            || !radar::disabled(),
            |v| matches!(
                v.trim().to_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        ));
        result["radarAdminUrl"] = Value::Null;
    }
    Ok(View {
        data: std::sync::Arc::new(result),
        revision: version,
    })
}

pub(super) fn password_valid(settings: &Map, current: &Value) -> bool {
    let Some(entered) = current.as_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Some(hash) = settings
        .get("password")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        bcrypt::verify(entered, hash).unwrap_or(false)
    } else {
        env::var("INITIAL_PASSWORD")
            .is_ok_and(|v| bool::from(v.as_bytes().ct_eq(entered.as_bytes())))
    }
}

pub(super) fn identity_change(
    old: &Map,
    data: &Map,
    current: &Value,
    new_password: bool,
) -> Option<Response> {
    let keys: Vec<_> = data
        .keys()
        .filter(|k| k.starts_with("oidc") || k.starts_with("entra") || k.as_str() == "passkeyMode")
        .collect();
    if keys.is_empty() {
        if new_password && has_password(old) && !password_valid(old, current) {
            return Some(error(StatusCode::UNAUTHORIZED, "Current password required"));
        }
        return None;
    }
    if ["oidcEnabled", "oidcAdmissionClaim", "oidcAllowedSubjects"]
        .iter()
        .any(|k| data.contains_key(*k))
    {
        let mut merged = old.clone();
        merged.extend(data.clone());
        if merged.get("oidcEnabled") == Some(&Value::Bool(true))
            && let Err((code, message)) = auth::oidc::policy(&merged)
        {
            return Some(
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"code":code,"message":message}})),
                )
                    .into_response(),
            );
        }
    }
    if !has_password(old) && (old.get("requireLogin") == Some(&Value::Bool(false)) || new_password)
    {
        return None;
    }
    if current.as_str().is_none_or(str::is_empty) {
        return Some((StatusCode::BAD_REQUEST,Json(json!({"error":{"code":"PASSWORD_REQUIRED","message":"currentPassword required for security-impacting setting changes","keys":keys}}))).into_response());
    }
    if !password_valid(old, current) {
        return Some((StatusCode::UNAUTHORIZED,Json(json!({"error":{"code":"PASSWORD_MISMATCH","message":"Invalid current password"}}))).into_response());
    }
    None
}
