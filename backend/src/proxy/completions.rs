// Adapt the public response after caching and metering the underlying chat call.
use super::*;
use futures_util::StreamExt;

fn project(v: &mut Value, model: &str) {
    let Some(choices) = v.get_mut("choices").and_then(Value::as_array_mut) else {
        return;
    };
    for (index, item) in choices.iter_mut().enumerate() {
        let text = item["message"]["content"]
            .as_str()
            .or_else(|| item["delta"]["content"].as_str())
            .or_else(|| item["text"].as_str())
            .unwrap_or_default();
        *item = json!({"text":text,"index":item["index"].as_u64().unwrap_or(index as u64),"logprobs":item["logprobs"],"finish_reason":item["finish_reason"]});
    }
    v["model"] = json!(model);
    v["object"] = json!("text_completion");
}
fn line(input: &[u8], model: &str) -> Bytes {
    if let Some(data) = input.strip_prefix(b"data:")
        && let Ok(mut v) = serde_json::from_slice::<Value>(data)
    {
        project(&mut v, model);
        return Bytes::from(format!("data: {v}\n"));
    }
    Bytes::copy_from_slice(input)
}
pub(super) async fn convert(response: Response, model: String) -> Response {
    let (mut head, body) = response.into_parts();
    head.headers.remove(header::CONTENT_LENGTH);
    if head
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|s| s.starts_with("text/event-stream"))
    {
        let mut input = body.into_data_stream();
        let stream = async_stream::try_stream! {
            let mut buffer=Vec::new();
            while let Some(chunk)=input.next().await{
                let chunk=chunk.map_err(std::io::Error::other)?;
                for part in chunk.split_inclusive(|b|*b==b'\n'){
                    buffer.extend_from_slice(part);
                    if buffer.len()>4*1024*1024{Err(std::io::Error::other("SSE line too long"))?}
                    if buffer.ends_with(b"\n"){
                        yield line(&buffer,&model);
                        buffer.clear();
                    }
                }
            }
            if !buffer.is_empty(){yield line(&buffer,&model);}
        };
        return Response::from_parts(head, Body::from_stream(typed(stream)));
    }
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024 * 1024).await else {
        return error(StatusCode::BAD_GATEWAY, "Invalid completion response");
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(head, Body::from(bytes));
    };
    project(&mut value, &model);
    Response::from_parts(head, Body::from(value.to_string()))
}
fn typed<S: futures_util::Stream<Item = std::io::Result<Bytes>>>(s: S) -> S {
    s
}

#[tokio::test]
async fn streamed_legacy_completion_keeps_split_unicode_and_done() -> Result<()> {
    let s = "data: {\"choices\":[{\"delta\":{\"content\":\"Привет\"}}]}\r\n\r\ndata: [DONE]\n\n";
    let input = futures_util::stream::iter(
        s.bytes()
            .map(|b| Ok::<_, std::io::Error>(Bytes::from(vec![b]))),
    );
    let response = Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(input))?;
    let out = convert(response, "requested".into()).await;
    let bytes = axum::body::to_bytes(out.into_body(), 4096).await?;
    let raw = std::str::from_utf8(&bytes)?;
    let v: Value =
        serde_json::from_str(raw.lines().next().unwrap().strip_prefix("data: ").unwrap())?;
    assert_eq!(v["object"], "text_completion");
    assert_eq!(v["model"], "requested");
    assert_eq!(v["choices"][0]["text"], "Привет");
    assert!(raw.ends_with("data: [DONE]\n\n"));
    Ok(())
}
