mod access;
mod provider;
mod status;
mod storage;
mod validate;
use super::*;
pub(super) use access::guard;
use axum::extract::{Path, Query};
use chrono::{SecondsFormat, Utc};
use provider::{Credential, PROVIDERS, Provider};
use storage::Change;
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}
fn generate(prefix: &str) -> String {
    format!(
        "{prefix}_{}_{:016x}",
        Utc::now().timestamp_millis(),
        rand::random::<u64>()
    )
}

pub(super) fn matches(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/agents/credentials" | "/api/v1/agents/tasks" | "/api/v1/agents/health"
    ) || path
        .strip_prefix("/api/v1/agents/tasks/")
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/v1/agents/credentials",
            get(storage::credentials)
                .post(storage::save)
                .options(preflight),
        )
        .route("/api/v1/agents/health", get(health).options(preflight))
        .route(
            "/api/v1/agents/tasks",
            get(storage::list)
                .post(create)
                .delete(storage::delete_query)
                .options(preflight),
        )
        .route(
            "/api/v1/agents/tasks/{id}",
            get(detail)
                .post(action)
                .delete(storage::delete)
                .options(preflight),
        )
}
async fn preflight() {}
fn problem(code: u16, message: &str) -> Response {
    (
        StatusCode::from_u16(code).unwrap(),
        Json(json!({"error":message})),
    )
        .into_response()
}
fn missing() -> Response {
    problem(404, "Task not found")
}
fn no_key(provider: Provider) -> Response {
    problem(
        400,
        &format!(
            "No active credentials configured for cloud agent provider: {}",
            provider.id()
        ),
    )
}
fn respond(data: Result<Value>) -> Response {
    match data {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}
async fn health(State(app): State<App>) -> Response {
    let secrets = app.shared.clone().unwrap();
    let credentials = app
        .store
        .run(move |db| {
            PROVIDERS
                .into_iter()
                .map(|p| Ok((p, storage::credential(db, &secrets, p, false)?)))
                .collect::<Result<Vec<_>>>()
        })
        .await;
    let entries = match credentials {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let checks = entries.into_iter().map(|(p, c)| async move {
        let mut v = json!({"id":p.id(),"name":p.name(),"connected":false,"latencyMs":0});
        let Some(c) = c else {
            v["error"] = json!("No credentials configured");
            return v;
        };
        let start = std::time::Instant::now();
        match tokio::time::timeout(Duration::from_secs(5), p.check(&c)).await {
            Ok(Ok(_)) => v["connected"] = json!(true),
            Ok(Err(e)) => v["error"] = json!(e.to_string()),
            Err(_) => v["error"] = json!("Connection timed out"),
        }
        v["latencyMs"] = json!(start.elapsed().as_millis());
        v
    });
    let providers = futures_util::future::join_all(checks).await;
    Json(json!({"providers":providers})).into_response()
}

async fn key(app: &App, p: Provider) -> Result<Option<Credential>> {
    let secrets = app.shared.clone().unwrap();
    app.store
        .run(move |db| storage::credential(db, &secrets, p, true))
        .await
}
async fn create(State(app): State<App>, bytes: axum::body::Bytes) -> Response {
    let v = match validate::parse(&bytes, validate::Schema::Task) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let p = Provider::parse(&v["providerId"]).unwrap();
    let c = match key(&app, p).await {
        Ok(Some(c)) => c,
        Ok(None) => return no_key(p),
        Err(e) => return internal(e),
    };
    let task = match p.create(&c, &v).await {
        Ok(task) => task,
        Err(e) => return problem(500, &e.to_string()),
    };
    match app
        .store
        .run(move |db| {
            storage::insert(db, &task)?;
            Ok(task)
        })
        .await
    {
        Ok(task) => (StatusCode::CREATED, Json(json!({"data":task}))).into_response(),
        Err(e) => internal(e),
    }
}
async fn lookup(app: &App, id: String) -> Result<Value, Box<Response>> {
    match app.store.run(move |db| storage::find(db, &id)).await {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(Box::new(missing())),
        Err(e) => Err(Box::new(internal(e))),
    }
}
async fn detail(State(app): State<App>, Path(id): Path<String>) -> Response {
    let mut task = match lookup(&app, id.clone()).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if task["status"] != "cancelled"
        && let Some(p) = Provider::parse(&task["providerId"])
        && let Some(external) = nonempty(&task["externalId"])
        && let Ok(Some(c)) = key(&app, p).await
        && let Ok(state) = p.status(&c, external).await
    {
        task = match app
            .store
            .run(move |db| storage::update(db, &id, Change::Sync(state)))
            .await
        {
            Ok(Some(t)) => t,
            Ok(None) => return missing(),
            Err(e) => return internal(e),
        };
    }
    Json(json!({"data":task})).into_response()
}
async fn action(
    State(app): State<App>,
    Path(id): Path<String>,
    bytes: axum::body::Bytes,
) -> Response {
    let v = match validate::parse(&bytes, validate::Schema::Action) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let task = match lookup(&app, id.clone()).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(p) = Provider::parse(&task["providerId"]) else {
        return problem(500, "Agent not found");
    };
    let action = v["action"].as_str().unwrap();
    let change = if action == "cancel" {
        Change::Status("cancelled")
    } else {
        let Some(external) = nonempty(&task["externalId"]) else {
            return problem(400, &format!("No external task to {action}"));
        };
        let c = match key(&app, p).await {
            Ok(Some(c)) => c,
            Ok(None) => return no_key(p),
            Err(e) => return internal(e),
        };
        match p
            .send(
                &c,
                external,
                if action == "approve" {
                    None
                } else {
                    v["message"].as_str()
                },
            )
            .await
        {
            Ok(update) => update,
            Err(e) => return problem(500, &e.to_string()),
        }
    };
    respond(
        app.store
            .run(move |db| Ok(json!({"success":true,"data":storage::update(db,&id,change)?})))
            .await,
    )
}
