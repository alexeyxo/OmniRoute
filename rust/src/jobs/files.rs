use super::*;
use axum::extract::{FromRequest, Multipart};

pub(super) const FIELDS: &str = "id,bytes,created_at,filename,purpose,expires_at";
pub(super) fn format(r: &Row) -> rusqlite::Result<Value> {
    Ok(
        json!({"object":"file","id":r.get::<_,String>("id")?,"bytes":r.get::<_,i64>("bytes")?,
        "created_at":r.get::<_,i64>("created_at")?,"filename":r.get::<_,String>("filename")?,
        "purpose":r.get::<_,String>("purpose")?,"expires_at":r.get::<_,Option<i64>>("expires_at")?}),
    )
}
pub(super) fn insert(
    db: &Connection,
    owner: &Owner,
    name: &str,
    purpose: &str,
    mime: &str,
    data: &[u8],
    ttl: Option<i64>,
) -> Result<String> {
    let id = make_id("file-");
    let created = now();
    let expires = ttl
        .or_else(|| (purpose == "batch").then_some(FILE_TTL))
        .map(|t| created.saturating_add(t));
    db.execute("INSERT INTO files(id,bytes,created_at,filename,purpose,content,mime_type,api_key_id,expires_at)
        VALUES(?,?,?,?,?,?,?,?,?)",params![id,data.len(),created,name,purpose,data,mime,owner.0,expires])?;
    Ok(id)
}
fn lookup(db: &Connection, owner: &Owner, id: &str) -> Result<Option<Value>> {
    Ok(db.query_row(&format!("SELECT {FIELDS} FROM files WHERE id=?1 AND deleted_at IS NULL AND (?2 IS NULL OR api_key_id=?2)"),params![id,owner.0],format).optional()?)
}
pub(super) async fn upload(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    req: Request,
) -> Response {
    let Ok(mut form) = Multipart::from_request(req, &app).await else {
        return bad("Missing file or purpose");
    };
    let mut file = None;
    let mut fields = HashMap::new();
    let large = || bad("File exceeds maximum allowed size of 512 MB");
    loop {
        let part = match form.next_field().await {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => return large(),
            Err(_) => return bad("Invalid multipart body"),
        };
        let key = part.name().unwrap_or_default().to_owned();
        if key == "file" && file.is_none() {
            let Some(name) = part.file_name().map(str::to_owned) else {
                return bad("Missing file or purpose");
            };
            let mime = part
                .content_type()
                .unwrap_or("application/octet-stream")
                .to_owned();
            let data = match part.bytes().await {
                Ok(b) if b.len() <= MAX_BYTES => b,
                Err(e) if e.status() != StatusCode::PAYLOAD_TOO_LARGE => {
                    return bad("Invalid multipart body");
                }
                _ => return large(),
            };
            file = Some((name, mime, data));
        } else if matches!(
            key.as_str(),
            "purpose" | "expires_after[anchor]" | "expires_after[seconds]"
        ) {
            let Ok(value) = part.text().await else {
                return bad("Invalid multipart body");
            };
            fields.entry(key).or_insert(value);
        }
    }
    let (Some((name, mime, data)), Some(purpose)) =
        (file, fields.remove("purpose").filter(|s| !s.is_empty()))
    else {
        return bad("Missing file or purpose");
    };
    let ttl = if fields
        .get("expires_after[anchor]")
        .is_some_and(|s| s == "created_at")
    {
        fields.get("expires_after[seconds]").and_then(|s| {
            let raw = s.trim_start();
            let n = raw
                .char_indices()
                .find(|(i, c)| !(c.is_ascii_digit() || *i == 0 && matches!(c, '+' | '-')))
                .map_or(raw.len(), |(i, _)| i);
            raw[..n].parse().ok()
        })
    } else {
        None
    };
    app.store
        .run(move |db| {
            let id = insert(db, &owner, &name, &purpose, &mime, &data, ttl)?;
            Ok(ok(
                lookup(db, &owner, &id)?.ok_or_else(|| anyhow::anyhow!("Missing uploaded file"))?
            ))
        })
        .await
        .unwrap_or_else(internal)
}
pub(super) async fn list(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    Query(q): Query<Params>,
) -> Response {
    app.store
        .run(move |db| Collection::Files.list(db, &owner, &q))
        .await
        .unwrap_or_else(internal)
}
pub(super) async fn metadata(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    Path(id): Path<String>,
    method: Method,
) -> Response {
    app.store.run(move|db|{
        if method==Method::DELETE {
            let n=db.execute("UPDATE files SET deleted_at=unixepoch(),content=NULL WHERE id=?1 AND deleted_at IS NULL AND (?2 IS NULL OR api_key_id=?2)",params![id,owner.0])?;
            if n==1{return Ok(ok(json!({"id":id,"object":"file","deleted":true})));}
        }else if let Some(file)=lookup(db,&owner,&id)?{return Ok(ok(file));}
        Ok(missing("File not found"))
    }).await.unwrap_or_else(internal)
}
fn attachment(name: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            encoded.push(b as char);
        } else {
            let _ = write!(encoded, "%{b:02X}");
        }
    }
    let ascii: String = name
        .encode_utf16()
        .take(255)
        .map(|u| match u8::try_from(u) {
            Ok(c) if c.is_ascii_alphanumeric() || b"_.-()[] ".contains(&c) => c as char,
            _ => '_',
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}
fn read_content(db: &Connection, owner: &Owner, id: &str, management: bool) -> Result<Response> {
    let file=db.query_row(
        "SELECT filename,mime_type,content FROM files WHERE id=?1 AND deleted_at IS NULL AND (?2 IS NULL OR api_key_id=?2)",
        params![id,owner.0],
        |r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<Vec<u8>>>(2)?))
    ).optional()?;
    let Some((name, mime, bytes)) = file else {
        return Ok(missing("File not found"));
    };
    let Some(data) = bytes else {
        return Ok(missing("File content not found"));
    };
    let content_type = mime
        .filter(|s| !s.is_empty())
        .and_then(|m| HeaderValue::from_str(&m).ok())
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let disposition = if management
        && name.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        && !name.contains(['"', '\\'])
    {
        format!(
            "attachment; filename=\"{}\"",
            if name.is_empty() { id } else { &name }
        )
    } else {
        attachment(&name)
    };
    Ok((
        [
            ("content-type", content_type),
            ("content-disposition", HeaderValue::from_str(&disposition)?),
            (
                "x-content-type-options",
                HeaderValue::from_static("nosniff"),
            ),
        ],
        data,
    )
        .into_response())
}
pub(super) async fn content(
    State(app): State<App>,
    Extension(owner): Extension<Owner>,
    Path(id): Path<String>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
) -> Response {
    let management = uri.path().starts_with("/api/files/");
    let mut result = app
        .store
        .run(move |db| read_content(db, &owner, &id, management))
        .await
        .unwrap_or_else(internal);
    if management {
        for (header, _) in CORS {
            result.headers_mut().remove(header);
        }
        result
    } else {
        (CORS, result).into_response()
    }
}
