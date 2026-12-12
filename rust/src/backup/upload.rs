use super::*;
use axum::extract::{FromRequest, Multipart, Request};

pub(super) async fn read(request: Request, app: &App) -> Result<(String, Bytes)> {
    let multipart = request
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("multipart/form-data"))
        });
    if !multipart {
        let filename =
            axum::extract::Query::<std::collections::BTreeMap<String, String>>::try_from_uri(
                request.uri(),
            )?
            .0
            .remove("filename")
            .unwrap_or_else(|| "import.sqlite".into());
        return Ok((filename, Bytes::from_request(request, app).await?));
    }
    let mut form = Multipart::from_request(request, app).await?;
    while let Some(field) = form.next_field().await? {
        if field.name() == Some("file") {
            let name = field.file_name().unwrap_or_default().to_owned();
            return Ok((name, field.bytes().await?));
        }
    }
    anyhow::bail!("Missing file")
}
