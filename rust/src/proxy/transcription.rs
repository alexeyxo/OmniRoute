use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

fn audio_format(file: &Field) -> &'static str {
    let name = file
        .filename
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ext = name
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .unwrap_or_default();
    if ext == "opus" {
        return "ogg";
    }
    if let Some(found) = ["wav", "mp3", "flac", "m4a", "ogg", "webm", "aac"]
        .into_iter()
        .find(|f| *f == ext)
    {
        return found;
    }
    let mime = file
        .mime
        .as_deref()
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/mp4" => "m4a",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/webm" => "webm",
        "audio/aac" => "aac",
        _ => "wav",
    }
}
// OpenRouter STT accepts JSON. Other providers still receive the original multipart fields.
pub(super) fn prepare(payload: &mut Value, fields: &[Field]) -> Result<(), Box<Response>> {
    let Some(file) = fields.iter().find(|f| f.name == "file") else {
        return Err(Box::new(bad("Missing audio file")));
    };
    payload["input_audio"] =
        json!({"data":STANDARD.encode(&file.data),"format":audio_format(file)});
    let text = |name: &str| {
        fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| String::from_utf8_lossy(&f.data))
    };
    for name in ["language", "response_format"] {
        if let Some(v) = text(name) {
            payload[name] = json!(v);
        }
    }
    // Number.parseFloat in the TS multipart handler consumes the numeric prefix.
    static NUMBER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?").unwrap()
    });
    if let Some(v) = text("temperature")
        && let Some(prefix) = NUMBER.find(v.trim_start())
        && let Ok(n) = prefix.as_str().parse::<f64>()
    {
        payload["temperature"] = json!(n);
    }
    let granularities: Vec<_> = fields
        .iter()
        .filter(|f| f.name == "timestamp_granularities[]")
        .map(|f| String::from_utf8_lossy(&f.data))
        .collect();
    if !granularities.is_empty() {
        payload["timestamp_granularities"] = json!(granularities);
    }
    if let Some(v) = text("provider") {
        payload["provider"] =
            serde_json::from_str(&v).map_err(|_| Box::new(openrouter::invalid_preferences()))?;
    }
    Ok(())
}
