use super::*;
use axum::{
    extract::Path,
    http::{HeaderMap, Method},
};
use std::sync::LazyLock;
static SUITES: LazyLock<Vec<Value>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../assets/evals.json")).unwrap());

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/evals", get(list).post(run))
        .route("/api/evals/{suiteId}", get(suite))
        .route(
            "/api/openapi/spec",
            get(|| async {
                (
                    [("content-type", "application/json")],
                    include_str!("../assets/openapi.json"),
                )
            }),
        )
        .route("/api/openapi/try", post(try_request))
}
async fn list(State(app): State<App>) -> Response {
    app.store.run(suite_index).await.unwrap_or_else(internal)
}
fn suite_index(db: &rusqlite::Connection) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    let mut suites = SUITES.clone();
    let ids = tx
        .prepare("SELECT id FROM eval_suites ORDER BY updated_at DESC,created_at DESC")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        suites.push(native::suites::read(&tx, &id)?)
    }
    let mut names = std::collections::BTreeSet::new();
    for suite in &mut suites {
        let custom = suite["source"] == "custom";
        let cases = suite["cases"].as_array_mut().unwrap();
        for case in cases.iter_mut() {
            if let Some(m) = case["model"].as_str().filter(|s| !s.trim().is_empty()) {
                names.insert(m.to_owned());
            }
            case.as_object_mut().unwrap().retain(|k, _| {
                matches!(
                    k.as_str(),
                    "id" | "name" | "input" | "model" | "expected" | "tags"
                )
            });
            if case["tags"].is_null() {
                case["tags"] = json!([])
            }
        }
        suite["caseCount"] = cases.len().into();
        suite.as_object_mut().unwrap().remove("createdAt");
        if !custom {
            suite["source"] = "built-in".into()
        }
        if suite["description"].is_null() {
            suite["description"] = "".into()
        }
    }
    let mut targets = vec![
        json!({"key":"suite-default:__default__","type":"suite-default","id":null,"label":"Suite defaults","description":"Use each case's built-in model"}),
    ];
    for name in names {
        targets.push(json!({"key":format!("model:{name}"),"type":"model","id":name,"label":format!("Model: {name}"),"description":"Force every case through one direct model"}))
    }
    for combo in dashboard::combo_rows(&tx)? {
        let Some(name) = combo["name"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let desc = combo["strategy"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("Runs through combo strategy {s:?}"))
            .unwrap_or_else(|| "Runs through the combo router".into());
        targets.push(json!({"key":format!("combo:{name}"),"type":"combo","id":name,"label":format!("Combo: {name}"),"description":desc}));
    }
    let keys=tx.prepare("SELECT id,name,is_active FROM api_keys WHERE source IS NOT 'system' ORDER BY created_at")?.query_map([],|r|Ok(json!({"id":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?,"isActive":r.get::<_,bool>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
    tx.commit()?;
    Ok(Json(
        json!({"suites":suites,"targets":targets,"apiKeys":keys,"recentRuns":[],"scorecard":null}),
    )
    .into_response())
}
async fn lookup(app: &App, id: &str) -> Result<Option<Value>> {
    if let Some(s) = SUITES.iter().find(|s| s["id"] == id) {
        return Ok(Some(s.clone()));
    }
    let id = id.to_owned();
    app.store
        .run(move |db| {
            if !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM eval_suites WHERE id=?)",
                [&id],
                |r| r.get::<_, bool>(0),
            )? {
                return Ok(None);
            }
            native::suites::read(db, &id).map(Some)
        })
        .await
}
fn missing_suite(status: StatusCode, id: &str) -> Response {
    (
        status,
        Json(json!({"error":format!("Suite not found: {id}")})),
    )
        .into_response()
}
async fn suite(State(app): State<App>, Path(id): Path<String>) -> Response {
    match lookup(&app, &id).await {
        Ok(Some(s)) => Json(s).into_response(),
        Ok(None) => missing_suite(StatusCode::NOT_FOUND, &id),
        Err(e) => internal(e),
    }
}
async fn run(State(app): State<App>, Json(body): Json<Value>) -> Response {
    let body = match validation::normalize("evalRun", body) {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    let id = body["suiteId"].as_str().unwrap_or_default();
    let s = match lookup(&app, id).await {
        Ok(Some(s)) => s,
        Ok(None) => return missing_suite(StatusCode::INTERNAL_SERVER_ERROR, id),
        Err(e) => return internal(e),
    };
    let Some(outputs) = body["outputs"].as_object() else {
        return bad("Missing outputs");
    };
    let mut results = vec![];
    for case in s["cases"].as_array().unwrap() {
        let start = std::time::Instant::now();
        let actual = outputs
            .get(case["id"].as_str().unwrap())
            .and_then(Value::as_str)
            .unwrap_or_default();
        let expected = case["expected"]["value"].as_str().unwrap_or_default();
        let (passed, mut details) = match case["expected"]["strategy"].as_str() {
            Some("contains") => (
                actual.to_lowercase().contains(&expected.to_lowercase()),
                json!({"searchTerm":expected}),
            ),
            Some("regex") if expected.encode_utf16().count() > 512 => (
                false,
                json!({"error":"Regex pattern too large for safe evaluation."}),
            ),
            Some("regex") => (
                regex::RegexBuilder::new(expected)
                    .dot_matches_new_line(true)
                    .build()
                    .is_ok_and(|r| r.is_match(actual)),
                json!({"pattern":expected}),
            ),
            _ => (
                actual == expected,
                json!({"expected":expected,"actual":actual}),
            ),
        };
        details["actualSnippet"] =
            String::from_utf16_lossy(&actual.encode_utf16().take(240).collect::<Vec<_>>()).into();
        results.push(json!({"caseId":case["id"],"caseName":case["name"],"passed":passed,"durationMs":start.elapsed().as_millis(),"details":details}));
    }
    let n = results.len();
    let passed = results.iter().filter(|r| r["passed"] == true).count();
    Json(json!({"suiteId":s["id"],"suiteName":s["name"],"results":results,"summary":{"total":n,"passed":passed,"failed":n-passed,"passRate":(passed*100+n/2)/n.max(1)}})).into_response()
}
async fn try_request(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(path) = body["path"]
        .as_str()
        .filter(|s| s.starts_with("/api/") || s.starts_with("/v1/"))
    else {
        return bad("Use a local API path");
    };
    let Ok(method) = body["method"].as_str().unwrap_or("GET").parse::<Method>() else {
        return bad("Invalid method");
    };
    if !matches!(
        method,
        Method::GET
            | Method::POST
            | Method::PUT
            | Method::PATCH
            | Method::DELETE
            | Method::HEAD
            | Method::OPTIONS
    ) {
        return bad("Invalid method");
    }
    let port = app.server.as_ref().unwrap().port;
    let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1:{port}{path}")) else {
        return bad("Bad URL");
    };
    if url.host_str() != Some("127.0.0.1")
        || url.port_or_known_default() != Some(port)
        || url.path() == "/api/openapi/try"
    {
        return bad("Invalid local route");
    }
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
    else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "HTTP client unavailable");
    };
    let mut req = client.request(method.clone(), url);
    if let Some(cookie) = headers.get("cookie") {
        req = req.header("cookie", cookie)
    }
    if let Some(h) = body["headers"].as_object() {
        for (name, v) in h {
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "authorization" | "x-api-key" | "accept" | "anthropic-version"
            ) && let Some(val) = v.as_str()
            {
                req = req.header(name, val)
            }
        }
    }
    if let Some(v) = body.get("body")
        && !matches!(method, Method::GET | Method::HEAD)
    {
        if let Some(v) = v.as_str() {
            req = req
                .header("content-type", "application/json")
                .body(v.to_owned())
        } else {
            req = req.json(v)
        }
    }
    let start = std::time::Instant::now();
    let Ok(mut res) = req.send().await else {
        return error(StatusCode::BAD_GATEWAY, "Local request failed");
    };
    let status = res.status();
    let mut h = json!({});
    for (name, v) in res.headers() {
        if name != "set-cookie" {
            h[name.as_str()] = json!(v.to_str().unwrap_or_default())
        }
    }
    let mut bytes = vec![];
    while let Ok(Some(chunk)) = res.chunk().await {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Response exceeds preview limit",
            );
        }
        bytes.extend_from_slice(&chunk)
    }
    let value: Value =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    Json(json!({"status":status.as_u16(),"statusText":status.canonical_reason(),"headers":h,"body":value,"latencyMs":start.elapsed().as_millis(),"contentType":h["content-type"]})).into_response()
}
