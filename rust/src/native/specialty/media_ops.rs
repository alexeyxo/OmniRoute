use super::*;
use axum::extract::{FromRequest, Multipart};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::multipart::{Form, Part};
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/images/upscale", post(upscale))
        .route("/api/v1/web/fetch", post(web))
}
pub(crate) async fn web(
    State(app): State<App>,
    policy: Policy,
    fixture: Fixture,
    Json(v): Json<Value>,
) -> Response {
    let start = Instant::now();
    let link = string(&v["url"]);
    let format = v["format"].as_str().unwrap_or("markdown");
    if !public_url(link)
        || !matches!(
            format,
            "markdown" | "text" | "html" | "links" | "screenshot"
        )
    {
        return plain(400, "Invalid URL or format");
    }
    let model = v["model"].as_str().unwrap_or("web-fetch").to_owned();
    let (p, target, body) = match string(&v["provider"]) {
        "firecrawl" | "" => (
            "firecrawl",
            "https://api.firecrawl.dev/v2/scrape",
            json!({"url":link,"formats":[if format=="text"{"markdown"}else{format}],"onlyMainContent":true}),
        ),
        "tavily-search" | "tavily" => (
            "tavily-search",
            "https://api.tavily.com/extract",
            json!({"urls":[link],"extract_depth":if v["depth"]==2{"advanced"}else{"basic"},"format":if format=="text"{"text"}else{"markdown"}}),
        ),
        _ => return plain(400, "Unsupported web fetch provider"),
    };
    let a = match credentials(&app, &policy, p, &model, None).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let c = match client() {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let Ok((s, r)) = fetch(
        c.post(url(target, &fixture))
            .bearer_auth(&a.secret)
            .json(&body),
    )
    .await
    else {
        return plain(502, "Web fetch failed");
    };
    if !s.is_success() {
        return plain(s.as_u16(), "Web fetch failed");
    }
    let result = if p == "firecrawl" {
        &r["data"]
    } else {
        &r["results"][0]
    };
    if !result.is_object() {
        return plain(502, "Invalid web fetch result");
    }
    let links = arr(&result["links"])
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let content = if format == "links" {
        json!(links).to_string()
    } else {
        [format, "markdown", "raw_content", "content"]
            .into_iter()
            .find_map(|k| result[k].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let meta = if v["include_metadata"] == true {
        let m = if p == "firecrawl" {
            &result["metadata"]
        } else {
            result
        };
        json!({"title":m["title"],"description":m["description"]})
    } else {
        Value::Null
    };
    if let Err(e) = record(&app, policy, a, model, p, s, start).await {
        return internal(e);
    }
    ([("access-control-allow-methods","POST, OPTIONS"),("access-control-allow-headers","*")],Json(json!({"provider":p,"url":link,"content":content,"links":links,"metadata":meta,"screenshot_url":result["screenshot"]}))).into_response()
}
async fn input(req: Request) -> Result<(Value, Vec<u8>)> {
    let mut v = json!({});
    let mut raw = vec![];
    if req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|s| s.to_str().ok())
        .is_some_and(|s| s.starts_with("multipart/form-data"))
    {
        let mut form = Multipart::from_request(req, &()).await?;
        while let Some(f) = form.next_field().await? {
            let name = f.name().unwrap_or_default().to_owned();
            if name == "image" {
                raw = f.bytes().await?.to_vec()
            } else {
                v[&name] = json!(f.text().await?)
            }
        }
    } else {
        let Json(body) = Json::<Value>::from_request(req, &()).await?;
        v = body;
        let data = string(&v["image"]);
        raw = STANDARD.decode(data.split_once(";base64,").map_or(data, |(_, s)| s))?;
    }
    anyhow::ensure!((1..=16 * 1024 * 1024).contains(&raw.len()), "Invalid image");
    Ok((v, raw))
}
async fn upscale(
    State(app): State<App>,
    policy: Policy,
    fixture: Fixture,
    req: Request,
) -> Response {
    let start = Instant::now();
    let Ok((v, bytes)) = input(req).await else {
        return plain(
            400,
            "Invalid request body. Send JSON or multipart/form-data with an image.",
        );
    };
    let model = string(&v["model"]);
    let p = "stability-ai";
    let kind = match model {
        "stability-ai/fast" => "fast",
        "stability-ai/conservative" => "conservative",
        "stability-ai/creative" => "creative",
        _ => return plain(400, "Unsupported upscale model"),
    };
    if kind != "fast" && !nonempty(&v["prompt"]) {
        return plain(400, "A prompt is required");
    }
    if relay::guard::detections(&v).is_some() {
        return plain(400, "Request blocked: potential prompt injection detected");
    }
    let (mime, name) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("image/png", "image.png")
    } else if bytes.starts_with(&[255, 216, 255]) {
        ("image/jpeg", "image.jpg")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        ("image/webp", "image.webp")
    } else {
        return plain(400, "Unsupported image format");
    };
    let a = match credentials(&app, &policy, p, model, None).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let mut form = Form::new()
        .part(
            "image",
            Part::bytes(bytes).file_name(name).mime_str(mime).unwrap(),
        )
        .text(
            "output_format",
            v["output_format"].as_str().unwrap_or("png").to_owned(),
        );
    for k in [
        "prompt",
        "negative_prompt",
        "creativity",
        "seed",
        "style_preset",
    ] {
        if nonempty(&v[k]) || v[k].is_number() {
            form = form.text(
                k,
                v[k].as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v[k].to_string()),
            )
        }
    }
    let c = match client() {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let target = url(
        &format!("https://api.stability.ai/v2beta/stable-image/upscale/{kind}"),
        &fixture,
    );
    let Ok((s, mut r)) = fetch(
        c.post(target)
            .bearer_auth(&a.secret)
            .header("accept", "application/json")
            .multipart(form),
    )
    .await
    else {
        return plain(502, "Image upscale provider error");
    };
    if !s.is_success() {
        return plain(s.as_u16(), "Image upscale provider error");
    }
    if kind == "creative" && nonempty(&r["id"]) {
        let job = string(&r["id"]);
        if !job
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return plain(502, "Invalid job id");
        }
        let target = url(
            &format!("https://api.stability.ai/v2beta/results/{job}"),
            &fixture,
        );
        let poll = async {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let (s, body) = fetch(
                    c.get(&target)
                        .bearer_auth(&a.secret)
                        .header("accept", "application/json"),
                )
                .await?;
                if s != StatusCode::ACCEPTED {
                    return Ok::<_, anyhow::Error>(body);
                }
            }
        };
        let Ok(Ok(result)) = tokio::time::timeout(Duration::from_secs(120), poll).await else {
            return plain(504, "Image upscale timed out");
        };
        r = result;
    }
    let encoded = string(&r["image"]);
    let Ok(image) = STANDARD.decode(encoded) else {
        return plain(
            502,
            "Stability AI upscale returned an image that is not valid",
        );
    };
    let mime = if image.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if image.starts_with(&[255, 216, 255]) {
        "image/jpeg"
    } else if image.starts_with(b"RIFF") && image.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        return plain(
            502,
            "Stability AI upscale returned an image that is not valid",
        );
    };
    let entry = if string(&v["response_format"]).eq_ignore_ascii_case("b64_json") {
        json!({"b64_json":encoded})
    } else {
        json!({"url":format!("data:{mime};base64,{encoded}")})
    };
    if let Err(e) = record(&app, policy, a, model.into(), p, s, start).await {
        return internal(e);
    }
    Json(json!({"created":chrono::Utc::now().timestamp(),"data":[entry],"upscale":{"provider":p,"model":kind,"factor":4}}))
        .into_response()
}
