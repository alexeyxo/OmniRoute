use super::*;
use axum::{
    extract::Path,
    http::{HeaderMap, Method},
};
use std::sync::LazyLock;
static SUITES: LazyLock<Vec<Value>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../evals.json")).unwrap());

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/evals", get(list).post(run))
        .route("/api/evals/{suiteId}", get(suite))
        .route(
            "/api/openapi/spec",
            get(|| async {
                (
                    [("content-type", "application/json")],
                    include_str!("../openapi.json"),
                )
            }),
        )
        .route("/api/openapi/try", post(try_request))
}
async fn list() -> Json<Vec<Value>> {
    let mut suites = SUITES.clone();
    for s in &mut suites {
        let cases = s["cases"].as_array_mut().unwrap();
        for c in cases.iter_mut() {
            c.as_object_mut().unwrap().remove("expected");
            if c["tags"].is_null() {
                c["tags"] = json!([])
            }
        }
        s["caseCount"] = cases.len().into()
    }
    Json(suites)
}
fn missing_suite(status: StatusCode, id: &str) -> Response {
    (
        status,
        Json(json!({"error":format!("Suite not found: {id}")})),
    )
        .into_response()
}
async fn suite(Path(id): Path<String>) -> Response {
    match SUITES.iter().find(|s| s["id"] == id) {
        Some(s) => Json(s).into_response(),
        None => missing_suite(StatusCode::NOT_FOUND, &id),
    }
}
async fn run(Json(body): Json<Value>) -> Response {
    let body = match validation::normalize("evalRun", body) {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    let id = body["suiteId"].as_str().unwrap_or_default();
    let Some(s) = SUITES.iter().find(|s| s["id"] == id) else {
        return missing_suite(StatusCode::INTERNAL_SERVER_ERROR, id);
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
        let (passed, details) = match case["expected"]["strategy"].as_str() {
            Some("contains") => (
                actual.to_lowercase().contains(&expected.to_lowercase()),
                json!({"searchTerm":expected}),
            ),
            Some("regex") => (
                regex::Regex::new(expected).is_ok_and(|r| r.is_match(actual)),
                json!({"pattern":expected}),
            ),
            _ => (
                actual == expected,
                json!({"expected":expected,"actual":actual}),
            ),
        };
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
