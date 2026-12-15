//! Only the worker that received the file can serve it. Scope by both job
//! and random handle after the ordinary job owner and connection checks.
use super::*;
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use std::collections::VecDeque;
const CAP: usize = 128 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(super) struct Files {
    entries: VecDeque<File>,
    size: usize,
}
struct File {
    job: String,
    id: String,
    bytes: Bytes,
    name: String,
    mime: String,
    until: Instant,
}
impl Files {
    pub(super) fn put(&mut self, job: &str, bytes: Vec<u8>, mime: &str, name: &str) -> String {
        let now = Instant::now();
        while self.entries.front().is_some_and(|f| {
            f.until < now || self.size + bytes.len() > CAP || self.entries.len() >= 2048
        }) {
            self.size -= self.entries.pop_front().unwrap().bytes.len();
        }
        let id = uuid::Uuid::new_v4().to_string();
        let link = format!("/api/v1/fal/jobs/{job}?artifact={id}");
        self.size += bytes.len();
        self.entries.push_back(File {
            job: job.to_owned(),
            id,
            bytes: bytes.into(),
            name: name
                .chars()
                .take(255)
                .map(|c| {
                    if c.is_ascii_alphanumeric() || "_.-".contains(c) {
                        c
                    } else {
                        '_'
                    }
                })
                .collect(),
            mime: mime.chars().take(512).collect(),
            until: now + TTL,
        });
        link
    }

    pub(super) fn get(&self, job: &str, id: &str) -> Response {
        let Some(f) = self
            .entries
            .iter()
            .find(|f| f.job == job && f.id == id && Instant::now() <= f.until)
        else {
            return plain(410, "Fal file expired or belongs to another worker");
        };
        let mime = if regex::Regex::new(r"^[a-zA-Z0-9_.+-]+/[a-zA-Z0-9_.+-]+(?:;[^\r\n]*)?$")
            .unwrap()
            .is_match(&f.mime)
            && axum::http::HeaderValue::from_str(&f.mime).is_ok()
        {
            &f.mime
        } else {
            "application/octet-stream"
        };
        let disposition = format!("attachment; filename=\"{}\"", f.name);
        (
            [
                ("content-type", mime),
                ("cache-control", "private, no-store"),
                ("x-content-type-options", "nosniff"),
                ("content-disposition", &disposition),
            ],
            f.bytes.clone(),
        )
            .into_response()
    }
}

// Use a byte-preserving Serde value until binary MessagePack fields have
// been converted. serde_json::Value cannot distinguish bytes from arrays.
use serde_cbor_2::Value as Native;
pub(super) fn realtime(raw: &[u8], job: &str, files: &mut Files) -> Result<Value> {
    let mut decoder = rmp_serde::Deserializer::from_read_ref(raw);
    decoder.set_max_depth(64);
    let value = Native::deserialize(&mut decoder)?;
    let mut artifacts = vec![];
    let output = convert(value, "$", job, files, &mut artifacts)?;
    let mut out = normalize(output);
    out["artifacts"].as_array_mut().unwrap().extend(artifacts);
    Ok(out)
}

fn convert(
    v: Native,
    path: &str,
    job: &str,
    files: &mut Files,
    artifacts: &mut Vec<Value>,
) -> Result<Value> {
    Ok(match v {
        Native::Bytes(bytes) => json!({"binary_base64":STANDARD.encode(bytes)}),
        Native::Array(items) => Value::Array(
            items
                .into_iter()
                .enumerate()
                .map(|(i, v)| convert(v, &format!("{path}[{i}]"), job, files, artifacts))
                .collect::<Result<_>>()?,
        ),
        Native::Map(items) => {
            let mut out = json!({});
            let mut binary = None;
            for (k, v) in items {
                let Native::Text(k) = k else {
                    anyhow::bail!("Invalid MessagePack field name")
                };
                if k == "content"
                    && let Native::Bytes(bytes) = v
                {
                    out[&k] = json!({"binary_base64":STANDARD.encode(&bytes)});
                    binary = Some(bytes);
                } else {
                    out[&k] = convert(v, &format!("{path}.{k}"), job, files, artifacts)?;
                }
            }
            if let (Some(bytes), Some(mime)) = (binary, out["content_type"].as_str()) {
                let name = out["file_name"].as_str().unwrap_or("realtime-output");
                let mut file = out.as_object().unwrap().clone();
                file.remove("content");
                file.insert("url".into(), json!(files.put(job, bytes, mime, name)));
                file.insert("path".into(), json!(path));
                artifacts.push(Value::Object(file));
            }
            out
        }
        other => serde_json::to_value(other)?,
    })
}

#[test]
fn files_require_the_same_job_and_expire() {
    let mut files = Files::default();
    files.put("first", vec![1, 2], "text/plain", "a/b.txt");
    let id = files.entries[0].id.clone();
    assert_eq!(files.get("second", &id).status(), 410);
    let response = files.get("first", &id);
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename=\"a_b.txt\""
    );
    files.entries[0].until = Instant::now() - Duration::from_secs(1);
    assert_eq!(files.get("first", &id).status(), 410);
}
