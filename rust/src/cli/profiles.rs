// Saved profiles are local to OmniRoute. Editing one never activates it.
use super::*;
use toml_edit::DocumentMut;

fn editable(doc: &DocumentMut) -> Option<&str> {
    if doc.get("model_provider")?.as_str()? != "omniroute" {
        return None;
    }
    if let Some(path) = doc.get("model_catalog_json") {
        let path = path.as_str()?;
        if !path.is_empty()
            && Path::new(path) != cli_root().ok()?.join(".codex/omniroute-models.json")
        {
            return None;
        }
    }
    let model = doc.get("model")?.as_str()?.trim();
    (!model.is_empty()).then_some(model)
}

fn config(item: &Value) -> Option<DocumentMut> {
    item["files"][0].as_str()?.parse().ok()
}
pub(super) fn metadata(item: &mut Value) {
    let doc = config(item);
    item["model"] = json!(doc.as_ref().and_then(editable));
    item["contextWindow"] = json!(
        doc.as_ref()
            .and_then(|doc| doc.get("model_context_window")?.as_integer())
            .filter(|n| (1..=100_000_000).contains(n))
    );
    item["authLabel"] = json!("unknown");
}

pub(super) async fn patch(
    State(app): State<App>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let data = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    let id = data["profileId"].as_str().unwrap_or_default().trim();
    if matches!(id, "" | "." | "..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return bad("Invalid profileId");
    }
    let tokens = match data.get("contextWindow") {
        Some(Value::Null) => None,
        Some(value)
            if value
                .as_f64()
                .is_some_and(|n| n.fract() == 0.0 && (1.0..=100_000_000.0).contains(&n)) =>
        {
            Some(value.as_f64().unwrap() as i64)
        }
        _ => return bad("Invalid contextWindow"),
    };
    if matches!(
        env::var("CLI_ALLOW_CONFIG_WRITES").as_deref(),
        Ok("false" | "0")
    ) {
        return error(StatusCode::FORBIDDEN, "CLI configuration is read only");
    }
    let id = id.to_owned();
    let edit = move || -> Result<Response> {
        let server = app.server.as_ref().unwrap();
        let _guard = server
            .cli
            .lock()
            .map_err(|_| anyhow::anyhow!("Configuration busy"))?;
        let secret = app.shared.as_ref().unwrap();
        let file = server.data.join("cli-profiles").join(&id);
        if !Uuid::try_parse(&id).is_ok_and(|uuid| uuid.to_string() == id) || !file.try_exists()? {
            return Ok(error(StatusCode::NOT_FOUND, "Profile not found"));
        }
        ensure!(file.symlink_metadata()?.is_file(), "Invalid profile");
        let mut item: Value = serde_json::from_str(&secret.decode(fs::read_to_string(&file)?)?)?;
        ensure!(
            item["id"] == id && item["tool"] == "codex",
            "Invalid profile"
        );
        let Some(mut doc) = config(&item).filter(|doc| editable(doc).is_some()) else {
            return Ok(bad("Profile has no editable OmniRoute model"));
        };
        if let Some(n) = tokens {
            doc["model_context_window"] = toml_edit::value(n);
        } else {
            doc.remove("model_context_window");
        }
        item["files"][0] = json!(doc.to_string());
        write(&file, Some(&secret.encode(&item.to_string())?))?;
        Ok(Json(json!({"success":true,"contextWindow":tokens})).into_response())
    };
    match tokio::task::spawn_blocking(edit).await {
        Ok(Ok(r)) => r,
        _ => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update profile",
        ),
    }
}
