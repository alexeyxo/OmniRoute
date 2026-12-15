use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use reqwest::Client;
use serde_json::{Value, json};
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}")
}
async fn mock() -> String {
    serve(Router::new().route("/chat/completions",post(|h:HeaderMap,Json(v):Json<Value>|async move{
        assert!(!h.contains_key("authorization"));
        match v["model"].as_str().unwrap(){
            "busy"=>(StatusCode::TOO_MANY_REQUESTS,[("retry-after","5")],"busy").into_response(),
            "invalid"=>(StatusCode::BAD_REQUEST,"bad request").into_response(),
            "stream"=>([("content-type","text/event-stream")],"data: {\"choices\":[{\"delta\":{\"content\":\"тест\"}}]}\n\ndata: [DONE]\n\n").into_response(),
            _=>Json(v).into_response()
        }
    })).route("/messages",post(|h:HeaderMap,Json(v):Json<Value>|async move{
        assert_eq!(h["anthropic-version"],"2023-06-01");
        if v["stream"]==true{
            return ([("content-type","text/event-stream")],"data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"hello\"}}\r\n\r\ndata: {\"type\":\"message_stop\"}\n\n").into_response()
        }
        Json(json!({"id":"msg","content":[{"type":"text","text":v["system"]}],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":3}})).into_response()
    }))).await
}
fn chat(model: &str) -> Value {
    json!({"model":model,"messages":[{"role":"system","content":"hello"},{"role":"user","content":"world"}]})
}
async fn start() -> String {
    let upstream = mock().await;
    let cfg = json!({"providers":{"local":{"alias":"l","models":["echo"],"base_url":upstream},"claude":{"format":"anthropic","base_url":upstream}},
        "aliases":{"fast":"primary"},"combos":[{"name":"primary","models":["l/busy","local/echo"]},{"name":"alternate","models":["l/first","l/second"],"strategy":"round-robin"}]});
    serve(
        omniroute::open(
            Some(&cfg.to_string()),
            Some("local-token".into()),
            None,
            None,
        )
        .unwrap(),
    )
    .await
}
fn client() -> Client {
    let mut h = HeaderMap::new();
    h.insert("authorization", "Bearer local-token".parse().unwrap());
    Client::builder().default_headers(h).build().unwrap()
}
#[tokio::test]
async fn auth_catalog() {
    let url = start().await;
    assert_eq!(
        reqwest::get(format!("{url}/v1/models"))
            .await
            .unwrap()
            .status(),
        401
    );
    for path in ["/models", "/api/v1", "/v1", "/v1/v1/models"] {
        let r = client().get(format!("{url}{path}")).send().await.unwrap();
        let v = r.json::<Value>().await.unwrap();
        assert!(
            v["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "l/echo")
        );
    }
}
#[tokio::test]
async fn failover_and_non_retry() {
    let url = start().await;
    let client = client();
    let post = |m: &str| {
        client
            .post(format!("{url}/v1/chat/completions"))
            .json(&chat(m))
            .send()
    };
    assert_eq!(
        post("fast").await.unwrap().json::<Value>().await.unwrap()["model"],
        "echo"
    );
    let busy = post("l/busy").await.unwrap();
    assert_eq!(busy.status(), 429);
    assert_eq!(busy.headers()["retry-after"], "5");
    let v = client
        .post(format!("{url}/api/combos"))
        .json(&json!({"name":"bad","models":["l/invalid","l/echo"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(v.status(), 201);
    assert_eq!(post("bad").await.unwrap().status(), 400);
    for expected in ["first", "second", "first"] {
        assert_eq!(
            post("alternate")
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()["model"],
            expected
        );
    }
    let r = client
        .get(format!("{url}/api/usage/history"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(
        r["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["model"] == "busy" && v["attempts"] == 2)
    );
}
#[tokio::test]
async fn legacy_and_pinned() {
    let url = start().await;
    let r = client()
        .post(format!("{url}/api/v1/completions"))
        .json(&json!({"model":"l/org/foo","prompt":["a","b"]}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(r["model"], "org/foo");
    assert_eq!(r["messages"][0]["content"], "a\nb");
    let r = client()
        .post(format!("{url}/v1/providers/local/chat/completions"))
        .json(&chat("claude/x"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}
#[tokio::test]
async fn native_and_translated_sse() {
    let url = start().await;
    for (path, model, needle) in [
        ("chat/completions", "l/stream", "тест"),
        ("chat/completions", "claude/a", "hello"),
        ("messages", "l/stream", "message_stop"),
    ] {
        let mut payload = chat(model);
        payload["stream"] = true.into();
        let r = client()
            .post(format!("{url}/v1/{path}"))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(r.headers()["content-type"], "text/event-stream");
        let text = r.text().await.unwrap();
        assert!(text.contains(needle));
        if path == "chat/completions" {
            assert!(text.ends_with("data: [DONE]\n\n"))
        }
    }
}
#[tokio::test]
async fn anthropic_translation() {
    let url = start().await;
    let v = client()
        .post(format!("{url}/chat/completions"))
        .json(&chat("claude/a"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "hello");
    assert_eq!(v["usage"]["total_tokens"], 10);
}
#[test]
fn bad_configs() {
    for config in [
        json!({"aliases":{"a":"b","b":"a"}}),
        json!({"providers":{"test":{"base_url":"file:///tmp"}}}),
        json!({"combos":[{"name":"a","models":["a"]}]}),
        json!({"providers":{"a":{"base_url":"http://localhost","alias":"b"},"b":{"base_url":"http://localhost"}}}),
    ] {
        assert!(omniroute::open(Some(&config.to_string()), None, None, None).is_err());
    }
}

#[tokio::test]
async fn token_estimate_counts_each_text_block_with_cl100k() {
    let url = start().await;
    let response=client().post(format!("{url}/v1/messages/count_tokens")).json(&json!({"messages":[{"role":"user","content":"abc"},{"role":"assistant","content":[{"type":"text","text":"😀"},{"type":"image"}]}]})).send().await.unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"input_tokens":3,"source":"local"})
    );
}

#[tokio::test]
async fn persisted_combos_and_rejected_cycle() {
    let path = std::env::temp_dir().join(format!("{}.sqlite", uuid::Uuid::new_v4()));
    let cfg = json!({"database":path,"providers":{"local":{"base_url":mock().await}}}).to_string();
    let server = || omniroute::open(Some(&cfg), None, None, None).unwrap();
    let url = serve(server()).await;
    let client = Client::new();
    let combo = client
        .post(format!("{url}/api/combos"))
        .json(&json!({"name":"composite","models":["local/ok"]}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let url2 = serve(server()).await;
    let detail = format!("{url2}/api/combos/{}", combo["id"].as_str().unwrap());
    let response = client
        .put(&detail)
        .json(&json!({"models":["composite"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let persisted = client
        .get(detail)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(persisted["models"][0], "local/ok");
    std::fs::remove_file(path).unwrap();
}
#[tokio::test]
async fn upload_keeps_file_and_rewrites_model() {
    use axum::extract::Multipart;
    let url = serve(Router::new().route(
        "/audio/transcriptions",
        post(|mut form: Multipart| async move {
            let mut data = json!({});
            while let Some(field) = form.next_field().await.unwrap() {
                let name = field.name().unwrap().to_string();
                data[name] = Value::String(field.text().await.unwrap());
            }
            Json(data)
        }),
    ))
    .await;
    let cfg = json!({"providers":{"local":{"base_url":url}}}).to_string();
    let base = serve(omniroute::open(Some(&cfg), None, None, None).unwrap()).await;
    let file = reqwest::multipart::Part::bytes("sample".as_bytes()).file_name("audio.wav");
    let form = reqwest::multipart::Form::new()
        .text("model", "local/whisper")
        .text("language", "ru")
        .part("file", file);
    let result = Client::new()
        .post(format!("{base}/v1/audio/transcriptions"))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({"language":"ru","model":"whisper","file":"sample"})
    );
}
