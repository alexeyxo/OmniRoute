//! Local dashboard operations sharing the same transactional store.
use super::*;
use axum::{
    body::Bytes,
    extract::{Path, Query},
    http::{HeaderMap, Uri},
};
use std::{collections::BTreeSet, sync::LazyLock};
mod account;
mod catalogue;
mod conductor;
mod config;
mod copilot;
mod history;
mod hooks;
mod imports;
mod integrations;
mod launch;
pub(crate) mod metrics;
mod network;
mod observations;
mod operations;
mod operator;
mod pages;
mod plugins;
mod pools;
mod preview;
mod providers;
mod recall;
mod reprice;
mod self_service;
pub(super) mod sessions;
mod subscriptions;
mod windows;
pub(super) static CATALOG: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("../../schema/panel.json")).unwrap());
type Params = BTreeMap<String, String>;
type Action = fn(&Connection, &Input) -> Result<Response>;
struct Input {
    app: App,
    uri: Uri,
    params: Params,
    q: Params,
    m: Method,
    v: Value,
}
impl Input {
    fn id(&self) -> &str {
        self.param("id")
    }
    fn param(&self, key: &str) -> &str {
        self.params.get(key).map_or("", String::as_str)
    }
    fn query(&self, key: &str) -> &str {
        self.q.get(key).map_or("", String::as_str)
    }
    fn text(&self, key: &str) -> &str {
        self.v[key].as_str().unwrap_or_default().trim()
    }
    fn path(&self) -> &str {
        self.uri.path().trim_start_matches("/api/")
    }
}
fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn ok(v: Value) -> Result<Response> {
    Ok(Json(v).into_response())
}
fn status(n: u16, v: Value) -> Result<Response> {
    Ok((StatusCode::from_u16(n)?, Json(v)).into_response())
}
fn fail(n: u16, msg: impl AsRef<str>) -> Result<Response> {
    status(n, json!({"error":msg.as_ref()}))
}
pub(super) fn getv(db: &Connection, ns: &str, k: &str) -> Result<Value> {
    let s: Option<String> = db
        .query_row(
            "SELECT value FROM key_value WHERE namespace=? AND key=?",
            params![ns, k],
            |r| r.get(0),
        )
        .optional()?;
    Ok(
        s.map(|s| serde_json::from_str(&s).unwrap_or(Value::String(s)))
            .unwrap_or_default(),
    )
}
pub(super) fn put(db: &Connection, ns: &str, key: &str, v: &Value) -> Result<()> {
    if v.is_null() {
        db.execute(
            "DELETE FROM key_value WHERE namespace=? AND key=?",
            params![ns, key],
        )?;
    } else {
        db.execute(
            "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES(?,?,?)",
            params![ns, key, v.to_string()],
        )?;
    }
    Ok(())
}
fn add(mut router: Router<App>, paths: &[(&str, &str)], op: Action) -> Router<App> {
    for &(p, verbs) in paths {
        let f = move |State(app): State<App>,
                      h: HeaderMap,
                      uri: Uri,
                      Path(params): Path<Params>,
                      Query(q): Query<Params>,
                      method: Method,
                      b: Bytes| async move {
            if !auth::valid(&app, &h) {
                return management::denied(StatusCode::UNAUTHORIZED, "Authentication required");
            }
            let m = if method == Method::HEAD {
                Method::GET
            } else {
                method
            };
            let v = if b.is_empty() {
                json!({})
            } else if let Ok(v) = serde_json::from_slice::<Value>(&b) {
                v
            } else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"Invalid JSON body"})),
                )
                    .into_response();
            };
            let input = Input {
                app: app.clone(),
                params,
                uri,
                q,
                m,
                v,
            };
            match app
                .store
                .run(move |db| {
                    let tx = db.unchecked_transaction()?;
                    let mut out = op(&tx, &input)?;
                    if out.status().is_success() {
                        tx.commit()?
                    }
                    if input.path().starts_with("plugins")
                        || input.path() == "guardrails"
                        || input.path() == "settings/quota/state"
                    {
                        for (k, v) in CORS {
                            out.headers_mut().insert(k, HeaderValue::from_static(v));
                        }
                    }
                    Ok(out)
                })
                .await
            {
                Ok(r) => r,
                Err(e) => internal(e),
            }
        };
        let mut methods = axum::routing::MethodRouter::new();
        for method in verbs.split_whitespace() {
            methods = match method {
                "GET" => methods.get(f),
                "POST" => methods.post(f),
                "PUT" => methods.put(f),
                "PATCH" => methods.patch(f),
                "DELETE" => methods.delete(f),
                _ => unreachable!(),
            };
        }
        router = router.route(&format!("/api/{p}"), methods);
    }
    router
}
pub(super) fn routes() -> Router<App> {
    let r = add(
        Router::new(),
        &[
            ("chaos/config", "GET PUT DELETE"),
            ("settings/quota-store", "GET PUT"),
            ("settings/cli-versions", "GET PUT"),
            ("settings/pii", "GET PUT"),
            ("settings/pii/test", "POST"),
            ("providers/web-session-contract", "GET"),
            ("providers/free-onboarding", "GET POST"),
            ("guardrails", "GET"),
            ("plugins/marketplace", "GET"),
        ],
        config::handle,
    );
    let r = add(
        r,
        &[
            ("middleware/hooks", "GET POST"),
            ("middleware/hooks/{name}", "GET PUT DELETE"),
        ],
        hooks::handle,
    );
    let r = add(
        r,
        &[
            ("settings/proxies/pool", "GET PUT PATCH DELETE"),
            ("admin/proxy-pool-visibility", "GET"),
            ("settings/proxies/batch-delete", "POST"),
            ("settings/proxies/batch-activate", "POST"),
            ("settings/proxies/bulk-import", "POST"),
            ("settings/free-proxies", "GET DELETE"),
            ("settings/free-proxies/stats", "GET"),
        ],
        pools::handle,
    );
    let r = add(
        r,
        &[
            ("v1/management/proxy-subscriptions", "GET POST"),
            ("v1/management/proxy-subscriptions/{id}", "GET PATCH DELETE"),
            ("v1/management/proxy-subscriptions/{id}/nodes", "GET"),
        ],
        subscriptions::handle,
    );
    let r = add(
        r,
        &[
            ("sync/tokens", "GET POST"),
            ("sync/tokens/{id}", "DELETE"),
            ("cache/reasoning", "GET DELETE"),
            ("analytics/auto-routing", "GET"),
            ("a2a/tasks/history", "GET"),
            ("logs/{id}", "GET"),
            ("webhooks/{id}/deliveries", "GET"),
            ("models/probe", "GET DELETE"),
        ],
        history::handle,
    );
    let r = add(
        r,
        &[
            ("plugins", "GET POST"),
            ("plugins/{name}", "GET DELETE"),
            ("plugins/{name}/config", "GET PUT"),
            ("plugins/scan", "POST"),
            ("plugins/marketplace/install", "POST"),
        ],
        plugins::handle,
    );
    let r = add(
        r,
        &[
            ("settings/oneproxy", "GET POST DELETE"),
            ("settings/oneproxy/rotate", "POST"),
            ("settings/transfer/catalog", "GET"),
            ("cli-tools/logs", "GET"),
            ("omniroute/status", "GET"),
            ("providers/{id}/test-message", "GET PUT"),
        ],
        operations::handle,
    );
    let r = add(r, &[("providers", "PATCH DELETE")], providers::handle);
    let r = add(
        r,
        &[
            ("cli-tools/detect", "GET"),
            ("cli-tools/all-statuses", "GET"),
            ("session-pools", "GET"),
            ("session-pools/{provider}", "GET"),
            ("settings/authz-inventory", "GET"),
            ("pricing/unpriced-usage", "GET"),
        ],
        catalogue::handle,
    );
    let r = add(r, &[("settings/quota/state", "GET POST")], windows::quota);
    let r = add(
        r,
        &[
            ("keys/{id}/self-service", "GET PUT"),
            ("keys/{id}/usage-limits", "GET"),
            ("usage/provider-window-costs", "GET"),
        ],
        account::handle,
    );
    let r = add(
        r,
        &[
            ("settings/obsidian/webdav", "GET POST DELETE"),
            ("plugins/{name}/activate", "POST"),
            ("plugins/{name}/deactivate", "POST"),
            ("providers/codex-cooldown", "POST"),
            ("providers/{id}/chatgpt-web-codex-doctor", "GET"),
            ("routing/decisions/{requestId}", "GET"),
            ("usage/route-explain/{id}", "GET"),
            ("modality-bridge/video/runtime", "GET"),
            ("modality-bridge/stats", "GET"),
        ],
        operator::handle,
    );

    let r = add(
        r,
        &[
            ("settings/proxies/traffic", "GET"),
            ("settings/proxies/pool/member-egress", "GET"),
            ("settings/proxies/pool/uniform-egress", "GET"),
            ("settings/proxies/pool/egress-observation", "GET"),
            ("settings/proxies/egress", "GET"),
            ("webhooks/validate-url", "POST"),
        ],
        network::handle,
    );
    let r = r.merge(network::routes());
    let r = add(
        r,
        &[
            ("memory/summarize", "POST"),
            ("memory/engine-status", "GET"),
            ("memory/retrieve-preview", "POST"),
            ("memory/reindex", "POST"),
        ],
        recall::handle,
    );

    let r = add(
        r,
        &[
            ("guardrails/test", "POST"),
            ("omniroute/route/preview", "POST"),
            ("translator/transform-stream", "POST"),
            ("compression/preview", "POST"),
            ("compression/compare", "POST"),
        ],
        preview::handle,
    );

    let r = add(r, &[("usage/reprice", "GET POST")], reprice::handle);

    let r = add(
        r,
        &[
            ("tools/traffic-inspector/requests", "GET DELETE"),
            ("tools/traffic-inspector/requests/{id}", "GET"),
            ("tools/traffic-inspector/requests/{id}/annotation", "PUT"),
            ("tools/traffic-inspector/export.har", "GET"),
            ("tools/traffic-inspector/sessions", "GET POST"),
            ("tools/traffic-inspector/sessions/{id}", "GET PATCH DELETE"),
            ("tools/traffic-inspector/sessions/{id}/requests", "POST"),
            ("tools/traffic-inspector/sessions/{id}/export.har", "GET"),
            ("settings/codex-wakeups", "GET"),
        ],
        sessions::handle,
    );

    let r = add(
        r,
        &[
            ("oauth/trae/import", "GET POST"),
            ("oauth/trae/authorize-state", "POST"),
            ("providers/zed/manual-import", "POST"),
            ("providers/agy-auth/import", "POST"),
            ("providers/agy-auth/import-bulk", "POST"),
            ("providers/codex-auth/import", "POST"),
            ("providers/codex-auth/import-bulk", "POST"),
            ("providers/claude-auth/import", "POST"),
            ("providers/claude-auth/import-bulk", "POST"),
        ],
        imports::handle,
    );
    let r = r.merge(imports::routes());
    let r = add(r, &[("copilot/chat", "POST")], copilot::handle);

    let r = add(r, &[("system/metrics", "GET")], metrics::system);
    r.merge(integrations::routes())
        .merge(conductor::routes())
        .merge(launch::routes())
        .merge(self_service::routes())
        .route("/metrics", get(metrics::scrape))
        .route("/api/v1/me/status", get(account::mine))
        .route("/api/docs", get(catalogue::docs))
        .route("/docs/api/search", get(pages::search))
        .route("/embed/quota", get(pages::widget))
        .route("/api/v1/models/health", get(catalogue::health))
}
