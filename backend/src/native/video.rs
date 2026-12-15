//! Isolated video broker. Frames live in memory and are scoped to an API key.
use super::*;
use axum::{
    body::{Bytes, to_bytes},
    extract::Query,
    http::{HeaderMap, Uri},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use services::local::{command, find};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    process::Stdio,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
type Params = BTreeMap<String, String>;
const DRILL: &str = "/api/modality-bridge/video/drilldown";
const EXTRACT: &str = "/api/modality-bridge/video/extract";
const REMOTE: &str = "/api/v1/video-bridge/drilldown";
const MB: usize = 1024 * 1024;
pub(super) fn internal(p: &str) -> bool {
    matches!(p, DRILL | EXTRACT)
}
pub(super) fn routes() -> Router<App> {
    let local = Router::new()
        .route(DRILL, get(handle).post(handle).delete(handle))
        .route(EXTRACT, post(handle))
        .route_layer(axum::middleware::from_fn(direct_local));
    local.route(REMOTE, get(handle).delete(handle))
}
struct Entry {
    owner: String,
    session: String,
    video: String,
    handle: String,
    created: Instant,
    size: usize,
    data: Value,
}
#[derive(Default)]
pub(crate) struct Cache {
    entries: std::sync::Mutex<VecDeque<Entry>>,
    busy: tokio::sync::Mutex<()>,
}
impl Cache {
    fn live(&self) -> std::sync::MutexGuard<'_, VecDeque<Entry>> {
        let mut items = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        items.retain(|e| e.created.elapsed() < Duration::from_secs(600));
        items
    }
    pub(super) fn usage(&self) -> (usize, usize) {
        let items = self.live();
        (items.iter().map(|e| e.size).sum(), items.len())
    }
    fn insert(&self, entry: Entry) {
        let mut items = self.live();
        items.retain(|e| {
            !(e.owner == entry.owner && e.session == entry.session && e.video == entry.video)
        });
        let mut used = entry.size;
        let mut count = 1;
        for old in items.iter().filter(|e| e.owner == entry.owner) {
            used += old.size;
            count += 1;
        }
        while count > 16 || used > 64 * MB {
            let Some(index) = items.iter().position(|e| e.owner == entry.owner) else {
                break;
            };
            used -= items.remove(index).unwrap().size;
            count -= 1;
        }
        items.push_back(entry);
        while items.len() > 64 || items.iter().map(|e| e.size).sum::<usize>() > 256 * MB {
            items.pop_front();
        }
    }
}
fn issue(n: u16, s: &str) -> Response {
    (
        StatusCode::from_u16(n).unwrap(),
        Json(relay::error_body(n, s)),
    )
        .into_response()
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn valid(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.trim() == s && !s.contains(char::is_control)
}
fn broker(h: &HeaderMap) -> bool {
    let Ok(expected) = env::var("OMNIROUTE_VIDEO_BROKER_TOKEN") else {
        return false;
    };
    expected.len() >= 32
        && h.get("x-omniroute-video-bridge-broker")
            .is_some_and(|s| bool::from(expected.as_bytes().ct_eq(s.as_bytes())))
}
async fn handle(
    State(app): State<App>,
    policy: Option<axum::Extension<keys::Policy>>,
    uri: Uri,
    Query(q): Query<Params>,
    req: Request,
) -> Response {
    let remote = uri.path() == REMOTE;
    let mut response = run(&app, policy, uri, q, req)
        .await
        .unwrap_or_else(internal_error);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if remote {
        for (k, v) in CORS {
            response
                .headers_mut()
                .insert(k, HeaderValue::from_static(v));
        }
    }
    response
}
pub(super) fn remote_enabled(settings: &BTreeMap<String, Value>) -> bool {
    if let Some(v) = settings
        .get("modalityBridgeVideoDrilldownRemoteEnabled")
        .and_then(Value::as_bool)
    {
        return v;
    }
    if settings.contains_key("videoBridgeDrilldownRemoteEnabled") {
        return settings.get("videoBridgeDrilldownEnabled") == Some(&json!(true))
            && settings.get("videoBridgeDrilldownRemoteEnabled") == Some(&json!(true));
    }
    env::var("OMNIROUTE_VIDEO_BRIDGE_DRILLDOWN_REMOTE_ENABLED").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}
fn internal_error(_: anyhow::Error) -> Response {
    issue(422, "Video extraction failed")
}
async fn run(
    app: &App,
    policy: Option<axum::Extension<keys::Policy>>,
    uri: Uri,
    q: Params,
    req: Request,
) -> Result<Response> {
    let cache = &app.server.as_ref().unwrap().video;
    let remote = uri.path() == REMOTE;
    let method = req.method().clone();
    let owner = if remote {
        let enabled = app
            .store
            .run(|db| {
                let settings = dashboard::values(db, "settings")?;
                Ok(remote_enabled(&settings))
            })
            .await?;
        if !enabled {
            return Ok(issue(
                403,
                "Video Bridge drill-down remote access is disabled",
            ));
        }
        let Some(p) = policy else {
            return Ok(issue(401, "An API key is required"));
        };
        p.id.clone()
    } else {
        if !broker(req.headers()) {
            let message = "This endpoint requires an authenticated internal loopback request";
            if uri.path() == DRILL {
                return Ok((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error":{"type":"invalid_request","message":message},
                        "requestId":uuid::Uuid::new_v4().to_string()
                    })),
                )
                    .into_response());
            }
            return Ok(issue(403, message));
        }
        if uri.path() == EXTRACT {
            let Ok(_lock) = cache.busy.try_lock() else {
                return Ok(issue(
                    503,
                    "Video extraction capacity is temporarily unavailable",
                ));
            };
            let Ok(bytes) = to_bytes(req.into_body(), 50 * MB).await else {
                return Ok(issue(413, "Video input is too large"));
            };
            return tokio::time::timeout(Duration::from_secs(60), extract(bytes, &q))
                .await
                .unwrap_or_else(|_| Ok(issue(504, "Video extraction deadline exceeded")));
        }
        let Some(id) = req
            .headers()
            .get("x-omniroute-video-bridge-principal")
            .and_then(|s| s.to_str().ok())
            .filter(|s| valid(s, 256) && s.bytes().all(|b| b.is_ascii_graphic()))
        else {
            return Ok(issue(403, "Missing internal principal"));
        };
        id.to_owned()
    };
    if method == Method::POST {
        let Ok(_lock) = cache.busy.try_lock() else {
            return Ok(issue(
                503,
                "Video extraction capacity is temporarily unavailable",
            ));
        };
        let Ok(b) = to_bytes(req.into_body(), 44 * MB).await else {
            return Ok(issue(413, "Video Bridge drill-down payload is too large"));
        };
        let Ok(data) = serde_json::from_slice::<Value>(&b) else {
            return Ok(issue(400, "Video Bridge drill-down payload is invalid"));
        };
        drop(b);
        return match tokio::time::timeout(Duration::from_secs(30), store(cache, owner, data)).await
        {
            Ok(Ok(response)) => Ok(response),
            _ => Ok(issue(400, "Video Bridge drill-down payload is invalid")),
        };
    }
    let get = |k: &str| q.get(k).map_or("", String::as_str);
    let session = get("sessionId");
    let video = get("videoRef");
    let handle = get("handle");
    if remote && !regex::Regex::new(r"^(?:v1\.[A-Za-z0-9_-]{43}|[0-9a-f]{64})$")?.is_match(handle)
        || !remote && (!valid(session, 128) || method == Method::GET && !valid(video, 4096))
    {
        return Ok(issue(400, "Invalid Video Bridge drill-down query"));
    }
    let matches = |e: &Entry| {
        e.owner == owner
            && if remote {
                e.handle == handle
            } else {
                e.session == session && (method == Method::DELETE || e.video == video)
            }
    };
    if remote {
        let mut names = std::collections::BTreeSet::new();
        if url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .any(|(k, _)| !names.insert(k))
            || (method == Method::DELETE && q.len() != 1)
            || q.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "handle" | "start" | "end" | "frames" | "limit" | "page" | "variant"
                )
            })
            || q.contains_key("limit") && q.contains_key("frames")
            || ["limit", "frames", "page"]
                .iter()
                .filter_map(|k| q.get(*k))
                .any(|s| s.is_empty() || s.len() > 9 || !s.bytes().all(|c| c.is_ascii_digit()))
        {
            return Ok(issue(400, "Invalid Video Bridge drill-down query"));
        }
    }
    let mut data = {
        let mut items = cache.live();
        if method == Method::DELETE {
            let n = items.len();
            items.retain(|e| !matches(e));
            return Ok(Json(json!({"removed":n-items.len()})).into_response());
        }
        let Some(entry) = items.iter().find(|e| matches(e)) else {
            return Ok(issue(404, "Video Bridge drill-down result was not found"));
        };
        entry.data.clone()
    };
    let duration = data["durationSeconds"].as_f64().unwrap();
    let start = q.get("start").map_or(0., |s| s.parse().unwrap_or(-1.));
    let end = q.get("end").map_or(duration, |s| s.parse().unwrap_or(-1.));
    let page = q
        .get("page")
        .map_or(0, |s| s.parse::<usize>().unwrap_or(usize::MAX));
    let variant = q.get("variant").map_or("detail", String::as_str);
    let default_count = if remote {
        match variant {
            "preview" => 3,
            "standard" => 6,
            _ => 8,
        }
    } else {
        16
    };
    let count = q
        .get("limit")
        .or(q.get("frames"))
        .map_or(default_count, |s| s.parse::<usize>().unwrap_or_default());
    if !(1..=if remote { 8 } else { 16 }).contains(&count)
        || page > 999999999
        || !matches!(variant, "preview" | "standard" | "detail")
        || !(0.0..end).contains(&start)
        || end > duration
    {
        return Ok(issue(400, "Invalid Video Bridge drill-down query"));
    }
    let frames = data["frames"].as_array_mut().unwrap();
    frames.retain(|v| {
        v["timestampSeconds"]
            .as_f64()
            .is_some_and(|t| (start..=end).contains(&t))
    });
    if frames.is_empty() {
        return Ok(issue(404, "Video Bridge drill-down result was not found"));
    }
    let more = frames.len() > (page + 1) * count;
    let offset = (page * count).min(frames.len());
    frames.drain(..offset);
    frames.truncate(count);
    if remote {
        if tokio::time::timeout(Duration::from_secs(30), variant_frames(&mut data, variant))
            .await
            .map_or(true, |r| r.is_err())
        {
            return Ok(issue(
                503,
                "Video Bridge drill-down is temporarily unavailable",
            ));
        }
        if !cache.live().iter().any(matches) {
            return Ok(issue(404, "Video Bridge drill-down result was not found"));
        }
        data["page"] = json!(page);
        data["variant"] = json!(variant);
        data["hasMore"] = json!(more)
    }
    if q.contains_key("start") || q.contains_key("end") {
        data["focusWindow"] = json!({"startSeconds":start,"endSeconds":end})
    }
    Ok(Json(data).into_response())
}
async fn variant_frames(data: &mut Value, variant: &str) -> Result<()> {
    let max = match variant {
        "preview" => 320,
        "standard" => 640,
        _ => 1280,
    };
    let parent = data["derivation"]["contentHash"].clone();
    let mut hash = Sha256::new();
    hash.update(json!(["video-drilldown/variant-v1", parent, variant]).to_string());
    let frames = data["frames"].as_array_mut().unwrap();
    for frame in frames.iter_mut() {
        if frame["width"].as_u64().unwrap() > max || frame["height"].as_u64().unwrap() > max {
            let raw = STANDARD.decode(text(&frame["dataUri"]).split_once(',').unwrap().1)?;
            let filter = format!("scale={max}:{max}:force_original_aspect_ratio=decrease");
            let bytes = process(
                "ffmpeg",
                &[
                    "-f",
                    "mjpeg",
                    "-i",
                    "pipe:0",
                    "-vf",
                    &filter,
                    "-frames:v",
                    "1",
                    "-c:v",
                    "mjpeg",
                    "-f",
                    "image2pipe",
                    "pipe:1",
                ],
                Bytes::from(raw),
                4 * MB,
            )
            .await?;
            let meta = probe(Bytes::from(bytes.clone()), true).await?;
            frame["width"] = meta["width"].clone();
            frame["height"] = meta["height"].clone();
            frame["dataUri"] = json!(format!("data:image/jpeg;base64,{}", STANDARD.encode(bytes)));
        }
        let uri = text(&frame["dataUri"]);
        hash.update(format!(
            "[{},{},{},{}]",
            frame["timestampSeconds"].as_f64().unwrap(),
            frame["width"],
            frame["height"],
            uri.len()
        ));
        hash.update(uri);
    }
    let (w, h) = frames.first().map_or((0, 0), |f| {
        (f["width"].as_u64().unwrap(), f["height"].as_u64().unwrap())
    });
    let d = &mut data["derivation"];
    d["contentHash"] = json!(format!("sha256:{}", hex::encode(hash.finalize())));
    d["parent"]["contentHash"] = parent;
    d["policy"] = json!(format!("{}/{variant}", text(&d["policy"])));
    d["version"] = json!("video-drilldown/variant-v1");
    d["resolution"] = json!({"width":w,"height":h});
    Ok(())
}
async fn process(bin: &str, args: &[&str], bytes: Bytes, limit: usize) -> Result<Vec<u8>> {
    let file = find(bin).ok_or_else(|| anyhow::anyhow!("missing video runtime"))?;
    let mut cmd = command(file);
    if matches!(bin, "ffmpeg" | "ffprobe") {
        cmd.args([
            "-v",
            "error",
            "-protocol_whitelist",
            "pipe",
            "-max_alloc",
            "67108864",
            "-threads",
            "1",
        ]);
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap().take((limit + 1) as u64);
    let mut data = vec![];
    let send = async move {
        let _ = stdin.write_all(&bytes).await;
        drop(stdin)
    };
    let (_, read) = tokio::join!(send, stdout.read_to_end(&mut data));
    read?;
    anyhow::ensure!(
        data.len() <= limit && child.wait().await?.success() && !data.is_empty(),
        "video processing failed"
    );
    Ok(data)
}
// Match sharp's default JPEG quality and optimized Huffman tables. The JFIF
// density marker is not part of the canonical bytes used for derivation hashes.
async fn canonical_jpeg(raw: Bytes) -> Result<Bytes> {
    if find("djpeg").is_none() || find("cjpeg").is_none() {
        // On FFmpeg-only hosts keep the existing encoding after a full decode.
        process(
            "ffmpeg",
            &[
                "-xerror",
                "-f",
                "mjpeg",
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-f",
                "hash",
                "pipe:1",
            ],
            raw.clone(),
            1024,
        )
        .await?;
        return Ok(raw);
    }
    let pixels = process("djpeg", &["-rgb"], raw, 8192 * 8192 * 3 + 256).await?;
    let mut data = process(
        "cjpeg",
        &["-quality", "80", "-optimize"],
        Bytes::from(pixels),
        4 * MB + 18,
    )
    .await?;
    if data.len() >= 20 && data.starts_with(b"\xff\xd8\xff\xe0\x00\x10JFIF\x00") {
        data.drain(2..20);
    }
    anyhow::ensure!(data.len() <= 4 * MB, "JPEG too large");
    Ok(Bytes::from(data))
}
async fn probe(bytes: Bytes, jpeg: bool) -> Result<Value> {
    let fmt = if jpeg {
        "jpeg_pipe,mjpeg"
    } else {
        "mov,matroska,webm,avi,mp4,mpeg,mpegts"
    };
    let raw = process(
        "ffprobe",
        &[
            "-format_whitelist",
            fmt,
            "-i",
            "pipe:0",
            "-show_entries",
            "format=duration:stream=codec_type,width,height,duration",
            "-of",
            "json",
        ],
        bytes,
        65536,
    )
    .await?;
    let v: Value = serde_json::from_slice(&raw)?;
    let stream = v["streams"]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["codec_type"] == "video"))
        .ok_or_else(|| anyhow::anyhow!("missing video"))?;
    for k in ["width", "height"] {
        anyhow::ensure!(
            stream[k].as_u64().is_some_and(|v| (1..=8192).contains(&v)),
            "frame dimensions"
        )
    }
    Ok(
        json!({"width":stream["width"],"height":stream["height"],"duration":v["format"]["duration"].as_str().or(stream["duration"].as_str())}),
    )
}
fn hash_part(hash: &mut Sha256, data: impl AsRef<[u8]>) {
    let bytes = data.as_ref();
    hash.update(bytes.len().to_string());
    hash.update(b":");
    hash.update(bytes);
}
fn derivation_token(value: &str) -> bool {
    value.len() <= 64
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

async fn store(cache: &Cache, owner: String, v: Value) -> Result<Response> {
    let session = text(&v["sessionId"]);
    let video = text(&v["videoRef"]);
    let d = &v["derivation"];
    let parent = text(&d["parentContentHash"]);
    let duration = v["durationSeconds"].as_f64().unwrap_or_default();
    anyhow::ensure!(
        valid(session, 128)
            && valid(video, 4096)
            && duration > 0.
            && duration <= 600.
            && parent.strip_prefix("sha256:").is_some_and(|s| s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
            && derivation_token(text(&d["policy"]))
            && derivation_token(text(&d["version"])),
        "Invalid payload"
    );
    let input = v["frames"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Missing frames"))?;
    anyhow::ensure!((1..=16).contains(&input.len()), "Invalid count");
    let mut frames = vec![];
    let mut size = 0;
    let mut hash = Sha256::new();
    for part in [
        "video-drilldown/v1",
        parent,
        text(&d["policy"]),
        text(&d["version"]),
        &duration.to_string(),
    ] {
        hash_part(&mut hash, part);
    }
    let mut ordered: Vec<_> = input.iter().collect();
    ordered.sort_by(|a, b| {
        a["timestampSeconds"]
            .as_f64()
            .partial_cmp(&b["timestampSeconds"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for f in ordered {
        let t = f["timestampSeconds"].as_f64().unwrap_or(-1.);
        let encoded = text(&f["dataUri"])
            .strip_prefix("data:image/jpeg;base64,")
            .unwrap_or_default();
        anyhow::ensure!(
            (0.0..=duration).contains(&t) && encoded.len() <= 6 * MB,
            "invalid frame"
        );
        let bytes = Bytes::from(STANDARD.decode(encoded)?);
        anyhow::ensure!(
            bytes.len() <= 4 * MB && bytes.starts_with(&[255, 216]) && bytes.ends_with(&[255, 217]),
            "invalid frame"
        );
        let meta = probe(bytes.clone(), true).await?;
        if let Some(first) = frames.first() {
            let first: &Value = first;
            anyhow::ensure!(
                first["width"] == meta["width"] && first["height"] == meta["height"],
                "Mixed resolutions"
            );
        }
        let bytes = canonical_jpeg(bytes).await?;
        size += bytes.len();
        anyhow::ensure!(size <= 32 * MB, "Frame budget exceeded");
        hash_part(&mut hash, t.to_string());
        hash_part(&mut hash, format!("{}x{}", meta["width"], meta["height"]));
        hash_part(&mut hash, &bytes);
        frames.push(json!({"dataUri":format!("data:image/jpeg;base64,{}",STANDARD.encode(&bytes)),"timestampSeconds":t,"width":meta["width"],"height":meta["height"]}))
    }
    let handle = format!("v1.{}", URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>()));
    let derivation = json!({"contentHash":format!("sha256:{}",hex::encode(hash.finalize())),"createdAt":chrono::Utc::now().timestamp_millis(),"format":"image/jpeg","parent":{"contentHash":parent,"referenceHash":format!("sha256:{}",keys::secret::fingerprint(video))},"policy":d["policy"],"resolution":{"width":frames[0]["width"],"height":frames[0]["height"]},"version":d["version"]});
    let data = json!({"derivation":derivation,"durationSeconds":duration,"frames":frames});
    cache.insert(Entry {
        owner,
        session: session.into(),
        video: video.into(),
        handle: handle.clone(),
        created: Instant::now(),
        size,
        data,
    });
    Ok((
        StatusCode::CREATED,
        [("x-omniroute-video-drilldown", handle)],
        Json(json!({"stored":true})),
    )
        .into_response())
}
async fn extract(bytes: Bytes, q: &Params) -> Result<Response> {
    if find("ffmpeg").is_none() || find("ffprobe").is_none() {
        return Ok(issue(503, "Video extraction runtime is unavailable"));
    }
    let mode = q.get("mode").map_or("frames", String::as_str);
    let n = q
        .get("frames")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or_default();
    if !(mode == "frames" && (1..=16).contains(&n) || mode == "audio" && q.len() == 1) {
        return Ok(issue(400, "Invalid Video Bridge extraction parameters"));
    }
    if q.keys().any(|k| {
        !matches!(
            k.as_str(),
            "mode" | "frames" | "samplingPolicy" | "start" | "end"
        )
    }) || q
        .get("samplingPolicy")
        .is_some_and(|v| !matches!(v.as_str(), "uniform" | "scene_aware" | "segment_aware"))
        || q.get("frames")
            .is_some_and(|v| v.len() > 2 || !v.bytes().all(|c| c.is_ascii_digit()))
    {
        return Ok(issue(400, "Invalid Video Bridge extraction parameters"));
    }
    let info = probe(bytes.clone(), false).await?;
    let duration = text(&info["duration"]).parse::<f64>()?;
    anyhow::ensure!(duration > 0. && duration <= 600., "invalid video duration");
    let mut args = vec![
        "-nostdin",
        "-format_whitelist",
        "mov,matroska,webm,avi,mp4,mpeg,mpegts",
        "-i",
        "pipe:0",
    ];
    if mode == "audio" {
        args.extend([
            "-vn", "-t", "600", "-ac", "1", "-ar", "16000", "-f", "wav", "pipe:1",
        ]);
        let raw = process("ffmpeg", &args, bytes, 20 * MB).await?;
        return Ok(Json(json!({"audio":{"channels":1,"sampleRateHz":16000,"dataUri":format!("data:audio/wav;base64,{}",STANDARD.encode(raw))},"durationSeconds":duration})).into_response());
    }
    let start = q
        .get("start")
        .map_or(0., |s| s.parse::<f64>().unwrap_or(-1.));
    let end = q
        .get("end")
        .map_or(duration, |s| s.parse::<f64>().unwrap_or(-1.));
    if !(0.0..end).contains(&start) || end > duration {
        return Ok(issue(400, "Invalid focus window"));
    }
    let n = n.min(((end - start).floor() as usize).max(1));
    // Select the first decoded frame at each requested midpoint in one pass.
    let due = (0..n)
        .map(|i| {
            format!(
                "gte(t,{:.3})",
                start + (i as f64 + 0.5) * (end - start) / n as f64
            )
        })
        .collect::<Vec<_>>()
        .join("+");
    let filter = format!(
        "select='gt({due},selected_n)',scale=w='min(1024,iw)':h='min(1024,ih)':force_original_aspect_ratio=decrease"
    );
    let count = n.to_string();
    args.extend([
        "-an",
        "-filter_threads",
        "1",
        "-fps_mode",
        "vfr",
        "-vf",
        &filter,
        "-frames:v",
        &count,
        "-c:v",
        "mjpeg",
        "-q:v",
        "2",
        "-f",
        "image2pipe",
        "pipe:1",
    ]);
    let out = process("ffmpeg", &args, bytes, 32 * MB).await?;
    let mut frames = vec![];
    let mut pos = 0;
    for (i, p) in out.windows(2).enumerate() {
        if p == [255, 217] {
            let data = &out[pos..i + 2];
            anyhow::ensure!(
                data.starts_with(&[255, 216]) && data.len() <= 4 * MB,
                "invalid jpeg"
            );
            frames.push(json!({"timestampSeconds":start+(frames.len() as f64+0.5)*(end-start)/n as f64,"dataUri":format!("data:image/jpeg;base64,{}",STANDARD.encode(data))}));
            pos = i + 2;
        }
    }
    anyhow::ensure!(frames.len() == n && pos == out.len(), "bad frame count");
    let policy = q.get("samplingPolicy").map_or("uniform", String::as_str);
    let mut sampling =
        json!({"candidateCount":0,"policyEffective":"uniform","policyRequested":policy});
    if q.contains_key("start") || q.contains_key("end") {
        sampling["focusWindow"] = json!({"startSeconds":start,"endSeconds":end});
    }
    Ok(
        Json(json!({"durationSeconds":duration,"frames":frames,"sampling":sampling}))
            .into_response(),
    )
}
