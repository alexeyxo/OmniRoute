mod chatgpt;
mod completions;
mod transcription;
use super::*;
use crate::{
    combo_trace::{Skip, Trace},
    config::Format,
    routing::Target,
};
use axum::{
    body::{Body, Bytes},
    extract::{FromRequest, Multipart},
    http::header,
};
use reqwest::multipart::{Form, Part};
use std::time::Instant;

pub const PATHS: &[&str] = &[
    "chat/completions",
    "completions",
    "embeddings",
    "responses",
    "messages",
    "messages/count_tokens",
    "images/generations",
    "audio/transcriptions",
    "audio/translations",
    "images/edits",
    "audio/speech",
    "moderations",
    "rerank",
    "videos/generations",
    "music/generations",
    "search",
];

struct Field {
    name: String,
    filename: Option<String>,
    mime: Option<String>,
    data: Bytes,
}
async fn multipart(req: Request, image: bool) -> Result<(Value, Vec<Field>)> {
    let mut form = Multipart::from_request(req, &()).await?;
    let mut fields = vec![];
    let mut model = None;
    while let Some(field) = form.next_field().await? {
        let name = field.name().unwrap_or_default().to_string();
        if name == "model" {
            model = Some(field.text().await?);
            continue;
        }
        fields.push(Field {
            name,
            filename: field.file_name().map(String::from),
            mime: field.content_type().map(String::from),
            data: field.bytes().await?,
        });
    }
    if image {
        ensure!(
            fields
                .iter()
                .any(|f| matches!(f.name.as_str(), "image" | "image[]") && !f.data.is_empty()),
            "Missing image"
        );
        ensure!(
            fields
                .iter()
                .any(|f| f.name == "prompt" && !f.data.is_empty()),
            "Missing prompt"
        );
    } else {
        ensure!(
            fields
                .iter()
                .any(|f| f.name == "file" && !f.data.is_empty()),
            "Missing audio file"
        );
    }
    Ok((json!({"model":model}), fields))
}
fn form(model: &str, fields: &[Field]) -> Result<Form> {
    let mut form = Form::new().text("model", model.to_owned());
    for f in fields {
        let mut part = Part::stream_with_length(f.data.clone(), f.data.len() as u64);
        if let Some(name) = &f.filename {
            part = part.file_name(name.clone())
        }
        if let Some(mime) = &f.mime {
            part = part.mime_str(mime)?
        }
        form = form.part(f.name.clone(), part);
    }
    Ok(form)
}
fn normalize(endpoint: &str, body: &mut Value) -> Result<()> {
    ensure!(body.is_object(), "Expected a JSON object");
    validation::inference(endpoint, body)?;
    if endpoint == "completions" && body["messages"].is_null() {
        let prompt = body
            .as_object_mut()
            .unwrap()
            .remove("prompt")
            .unwrap_or_default();
        let text = match prompt {
            Value::String(s) => s,
            Value::Array(a) => a
                .iter()
                .map(|s| s.as_str().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => anyhow::bail!("Missing prompt"),
        };
        body["messages"] = json!([{"role":"user","content":text}]);
    }
    if matches!(endpoint, "chat/completions" | "completions" | "messages") {
        ensure!(
            body["messages"]
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.iter().all(|m| m["role"].is_string())),
            "Expected non-empty messages"
        );
    }
    if matches!(
        endpoint,
        "embeddings" | "responses" | "moderations" | "audio/speech"
    ) {
        ensure!(!body["input"].is_null(), "Missing input")
    }
    ensure!(
        body["stream"].is_null() || body["stream"].is_boolean(),
        "Invalid stream flag"
    );
    Ok(())
}

// The dashboard translator shows provider usage before the chat context allowance.
#[derive(Clone, Copy)]
pub(crate) struct TranslatorPreview;

#[derive(Clone)]
pub(crate) struct TestConnection(pub String);

pub fn forward(
    state: State<App>,
    req: Request,
) -> futures_util::future::BoxFuture<'static, Response> {
    Box::pin(async move {
        let mut trace = None;
        let mut legacy = None;
        let mut response = forward_inner(&state.0, req, &mut trace, &mut legacy).await;
        if let Some(model) = legacy
            && response.status().is_success()
        {
            response = completions::convert(response, model).await;
        }
        if let (Some(trace), Some(server)) = (trace, &state.0.server) {
            trace.finish(&server.combo_traces, &mut response);
        }
        response
    })
}
async fn forward_inner(
    gateway: &App,
    req: Request,
    trace: &mut Option<Trace>,
    legacy: &mut Option<String>,
) -> Response {
    let app = gateway.clone();
    let preview = req.extensions().get::<TranslatorPreview>().is_some();
    let compression_header = req
        .headers()
        .get("x-omniroute-compression")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let fixture_port = req.extensions().get::<AudioFixturePort>().copied();
    let test_connection = req.extensions().get::<TestConnection>().cloned();
    // Internal diagnostics price provider usage before applying the client context allowance.
    let diagnostic = test_connection.is_some();
    let summary = req.extensions().get::<handoff::SummaryRequest>().cloned();
    let path = req.uri().path().to_owned();
    let suffix = path.split_once("/responses/").map(|(_, v)| v);
    if suffix.is_some_and(|s| {
        !s.split('/')
            .all(|part| config::valid_name(part) && !matches!(part, "." | ".."))
    }) {
        return bad("Invalid response path");
    }
    let endpoint = if path.ends_with("/multimodal-embeddings") && suffix.is_none() {
        &"embeddings"
    } else if suffix.is_some() {
        &"responses"
    } else {
        let Some(endpoint) = PATHS.iter().find(|e| path.ends_with(&format!("/{e}"))) else {
            return admin::missing();
        };
        endpoint
    };
    let pin = path
        .split_once("/providers/")
        .and_then(|(_, s)| s.split_once('/'))
        .map(|(id, _)| id);
    if path.starts_with("/api/v1/providers/")
        && let Some(id) = pin
        && !config::registered_name(id)
    {
        return bad(format!("Unknown provider: {id}"));
    }
    let policy = req.extensions().get::<keys::Policy>().cloned();
    let principal = policy
        .as_ref()
        .map(|p| p.id.as_str())
        .or_else(|| {
            req.extensions()
                .get::<Arc<native::relay::Principal>>()
                .map(|p| p.0.as_str())
        })
        .or_else(|| {
            req.extensions()
                .get::<mcp::Caller>()
                .map(|c| c.owner.as_str())
        })
        .map(str::to_owned);
    let no_log = policy.as_ref().is_some_and(|p| p.no_log)
        || req
            .headers()
            .get("x-omniroute-no-log")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
    let cache = if app.server.is_some()
        && !policy.as_ref().is_some_and(|p| p.no_log)
        && matches!(
            *endpoint,
            "chat/completions" | "messages" | "completions" | "responses"
        ) {
        cache::headers(req.headers(), principal.as_deref())
    } else {
        cache::RequestCache::default()
    };
    let device = (!preview
        && summary.is_none()
        && policy.is_some()
        && app.server.is_some()
        && matches!(
            *endpoint,
            "chat/completions" | "messages" | "completions" | "responses"
        )
        && suffix.is_none())
    .then(|| keys::devices::Device::from_headers(req.headers()));
    let session = cache.relay_session(req.headers());
    let proxy_session = egress::rotation::header_key(req.headers());
    let identity = conversations::Identity::new(req.headers());
    // Keep the run-receipt digest independent from conversation grouping.
    let run_hash = req
        .headers()
        .get("x-omniroute-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 256)
        .map(keys::secret::fingerprint);
    let mut tags = app
        .server
        .as_ref()
        .filter(|_| matches!(*endpoint, "chat/completions" | "messages") && !no_log)
        .map(|s| signatures::Context::new(s.signatures.clone(), req.headers()));
    let background = ["x-task-type", "x-request-priority", "x-initiator"]
        .iter()
        .any(|k| {
            req.headers()
                .get(*k)
                .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"background"))
        });
    let sse = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.contains("text/event-stream"));
    let (mut body, fields) = if matches!(
        *endpoint,
        "audio/transcriptions" | "audio/translations" | "images/edits"
    ) {
        match multipart(req, *endpoint == "images/edits").await {
            Ok(v) => v,
            Err(e) => return bad(e),
        }
    } else {
        match Json::<Value>::from_request(req, &()).await {
            Ok(Json(v)) => (v, vec![]),
            Err(e) => return error(e.status(), e.body_text()),
        }
    };
    if *endpoint == "messages/count_tokens" {
        if !body["messages"].is_array() {
            return bad("Missing messages");
        }
        return match tokio::task::spawn_blocking(move || native::tokens::messages(&body)).await {
            Ok(n) => Json(json!({"input_tokens":n,"source":"local"})).into_response(),
            Err(e) => internal(e.into()),
        };
    }
    if *endpoint == "completions" && !preview {
        *legacy = body["model"].as_str().map(str::to_owned);
    }
    let proxy_session = proxy_session.or_else(|| {
        app.server
            .as_ref()
            .and_then(|_| egress::rotation::body_key(&body))
    });
    let validation = normalize(endpoint, &mut body);
    if pin.is_some()
        && (validation.is_err() || body["model"].as_str().is_none_or(|s| s.trim().is_empty()))
    {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"Invalid request","type":"invalid_request_error","code":"bad_request"}}))).into_response();
    }
    if let Err(e) = validation {
        return bad(e);
    }
    if sse && body.get("stream").is_none() {
        body["stream"] = true.into()
    }
    if let Some(forced) = policy
        .as_ref()
        .and_then(|p| p.restrictions.forced.as_deref())
    {
        body["model"] = json!(forced);
    }
    let Some(requested) = body["model"].as_str() else {
        return bad("Missing model");
    };
    if requested.len() > 512 {
        return bad("Model identifier too long");
    }
    if !preview
        && app.server.is_some()
        && let Some(p) = &policy
        && p.token_limits
        && let Some(denial) = quota::tokens::check(&app, &p.id, None, requested).await
    {
        return denial;
    }
    let snapshot = match app.current().await {
        Ok(s) => s,
        Err(e) if app.shared.is_some() => {
            eprintln!("Dashboard routing unavailable: {e}");
            return unsupported();
        }
        Err(e) => return internal(e),
    };
    let allowed = |p: &keys::Policy, name: &str| {
        let mapped = snapshot.mapped(name);
        if pin.is_none() && snapshot.combos.iter().any(|c| c.name == mapped) {
            !p.restrictions.blocked(name) && p.allows_combo(mapped)
        } else {
            p.allows(name)
        }
    };
    if let Some(policy) = &policy {
        let full = pin.map(|id| format!("{id}/{requested}"));
        if !allowed(policy, full.as_deref().unwrap_or(requested)) {
            return error(StatusCode::FORBIDDEN, "Model not allowed");
        }
        let original = snapshot.routes.discovery_target(requested);
        if original != requested && !allowed(policy, original) {
            return error(StatusCode::FORBIDDEN, "Model not allowed");
        }
    }
    let discovered = snapshot.routes.discovery_target(requested);
    if !preview && discovered != requested {
        native::count_discovery(&app, Some(discovered)).await;
    }
    let reasoning_rule = if app.server.is_some()
        && pin.is_none()
        && matches!(*endpoint, "chat/completions" | "responses" | "messages")
    {
        reasoning::route(&snapshot, requested, &body, policy.as_ref(), None)
    } else {
        None
    };
    let target = reasoning_rule.as_ref().and_then(|d| d.target);
    if let (Some(target), Some(p)) = (target, &policy)
        && (!allowed(p, target) || !allowed(p, snapshot.routes.discovery_target(target)))
    {
        return error(StatusCode::FORBIDDEN, "Model not allowed");
    }
    let requested = target.unwrap_or(requested);
    if let Some(rule) = &reasoning_rule
        && let Some(error) = rule.rejection(&snapshot, requested)
    {
        return error;
    }
    let preferred = app
        .server
        .as_ref()
        .filter(|_| {
            summary.is_none()
                && target.is_none()
                && pin.is_none()
                && matches!(*endpoint, "chat/completions" | "messages" | "responses")
        })
        .and_then(|s| {
            tasks::choose(
                &snapshot.settings,
                &s.task_stats,
                &body,
                requested,
                background,
            )
        });
    if let (Some(model), Some(policy)) = (&preferred, &policy)
        && !allowed(policy, model)
    {
        return error(StatusCode::FORBIDDEN, "Task model not allowed");
    }
    let requested = preferred.as_deref().unwrap_or(requested);
    let requested = if pin.is_none() {
        snapshot.mapped(requested)
    } else {
        requested
    };
    let requested = if app.server.is_some()
        && pin.is_none()
        && !snapshot.routes.aliases.contains_key(requested)
        && !snapshot.combos.iter().any(|c| c.name == requested)
    {
        dashboard::DEPRECATIONS
            .get(requested)
            .map_or(requested, String::as_str)
    } else {
        requested
    };
    let mut targets = match snapshot.routes.resolve(
        requested,
        pin,
        &snapshot.combos,
        &mut *app.counters.lock().await,
    ) {
        Ok(v) => v,
        Err(_) if app.shared.is_some() && app.server.is_none() => return unsupported(),
        Err(e) => return bad(e),
    };
    if app.server.is_some()
        && pin.is_none()
        && let Err(e) = mcp::selection::order(&app, &snapshot, requested, &mut targets).await
    {
        return internal(e);
    }
    let providers = &snapshot.routes.providers;
    if let Some(rule) = &reasoning_rule
        && snapshot.combos.iter().any(|c| c.name == requested)
    {
        targets.retain(|t| {
            rule.compatible(&snapshot, &format!("{}/{}", providers[t.index].id, t.model))
        });
        if targets.is_empty() {
            return bad("Reasoning routing policy leaves no compatible combo target");
        }
    }
    if app.shared.is_some() {
        // Try each active account in priority order before changing models.
        targets = targets
            .into_iter()
            .flat_map(|t| {
                providers
                    .iter()
                    .enumerate()
                    .filter(move |(_, p)| p.id == providers[t.index].id)
                    .map(move |(index, _)| Target {
                        index,
                        model: t.model.clone(),
                    })
            })
            .collect();
    }
    if app.server.is_some()
        && pin.is_none()
        && let Some(chain) = snapshot.fallbacks.get(requested)
    {
        let model = targets
            .first()
            .map(|t| t.model.clone())
            .unwrap_or_else(|| requested.into());
        for id in chain {
            for (index, p) in providers.iter().enumerate() {
                if (&p.id == id || &p.alias == id)
                    && !targets.iter().any(|t| t.index == index && t.model == model)
                {
                    targets.push(Target {
                        index,
                        model: model.clone(),
                    })
                }
            }
        }
    }
    if let Some(p) = &policy {
        if !p.restrictions.blocked.is_empty() {
            targets.retain(|t| {
                let provider = &providers[t.index];
                !p.restrictions
                    .blocked(&format!("{}/{}", provider.alias, t.model))
                    && !p
                        .restrictions
                        .blocked(&format!("{}/{}", provider.id, t.model))
            });
            if targets.is_empty() {
                return error(StatusCode::FORBIDDEN, "Model not allowed");
            }
        }
        if !p.restrictions.preferred.is_empty() {
            targets.sort_by_key(|t| {
                providers[t.index]
                    .connection
                    .as_ref()
                    .and_then(|id| p.restrictions.preferred.iter().position(|v| v == id))
                    .unwrap_or(usize::MAX)
            });
        }
    }
    // An alias or combo grant alone cannot authorize an ungranted resolved target.
    if let Some(groups) = policy.as_ref().and_then(|p| p.groups.as_ref()) {
        targets
            .retain(|t| groups.target(&providers[t.index].id, &providers[t.index].alias, &t.model));
        if targets.is_empty() {
            return error(StatusCode::FORBIDDEN, "Model not allowed");
        }
    }
    if let Some(name) = policy.as_ref().and_then(|p| p.provider.as_ref()) {
        targets.retain(|t| &providers[t.index].id == name);
        if targets.is_empty() {
            return error(StatusCode::FORBIDDEN, "Provider not allowed");
        }
    }
    if let Some(p) = &policy
        && !p.connections.is_empty()
    {
        targets.retain(|t| {
            providers[t.index]
                .connection
                .as_ref()
                .is_some_and(|c| p.connections.contains(c))
        });
        if targets.is_empty() {
            return error(StatusCode::FORBIDDEN, "Connection not allowed");
        }
    }
    if let Some(TestConnection(id)) = test_connection {
        targets.retain(|t| providers[t.index].connection.as_ref() == Some(&id));
        if targets.is_empty() {
            return bad("Test connection unavailable");
        }
    }
    if let Some(ref internal) = summary {
        targets.retain(|t| providers[t.index].connection.as_ref() == Some(&internal.0));
        if targets.is_empty() {
            return bad("Summary account unavailable");
        }
    }
    if let Some(denial) = policy.as_ref().and_then(|p| p.budget_denial.as_ref()) {
        targets.retain(|t| billing::flat_rate(&providers[t.index].id));
        if targets.is_empty() {
            return denial.response(true);
        }
    }
    if let Some(p) = &policy
        && p.quotas.models.is_some()
        && !allowed(p, requested)
    {
        return error(StatusCode::FORBIDDEN, "Model not allowed");
    }
    if app.server.is_some() && requested.starts_with("qtSd/") {
        let name = requested.to_owned();
        let pins=app.store.run(move|db|{
            let mut stmt=db.prepare("SELECT json_extract(m.value,'$.connectionId') FROM combos c,json_each(c.data,'$.models') m
                WHERE c.name=? AND json_extract(c.data,'$.strategy')='quota-share'")?;
            Ok(stmt.query_map([name],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?)
        }).await;
        let pins = match pins {
            Ok(v) => v,
            Err(e) => return internal(e),
        };
        targets.retain(|t| {
            providers[t.index]
                .connection
                .as_ref()
                .is_some_and(|c| pins.contains(c))
        });
        if targets.is_empty() {
            return error(StatusCode::FORBIDDEN, "Quota connection not allowed");
        }
    }
    if app.server.is_some()
        && let Some(p) = &policy
        && p.quotas.allocated
    {
        match quota::filter(&app, &snapshot, p.id.clone(), &mut targets).await {
            Ok(Some(response)) => return response,
            Ok(None) => {}
            Err(e) => return internal(e),
        }
    }
    if let (Some(server), Some(p), Some(device)) = (&app.server, &policy, device) {
        server.key_devices.record(&p.id, device);
    }
    let handoff =
        if pin.is_none() && matches!(*endpoint, "chat/completions" | "messages" | "responses") {
            handoff::Relay::load(&app, &snapshot, requested, session.clone())
                .await
                .unwrap_or_default()
        } else {
            None
        };
    let stream = body["stream"] == true;
    let endpoint = if *endpoint == "completions" {
        "chat/completions"
    } else {
        endpoint
    };
    let client_usage = !preview
        && !diagnostic
        && app.server.is_some()
        && matches!(endpoint, "chat/completions" | "messages");
    let mut last = None;
    let mut group_end = 0;
    let mut locked = false;
    let model_endpoint = matches!(endpoint, "chat/completions" | "messages" | "responses");
    let conversation =
        if model_endpoint && !preview && !no_log && summary.is_none() && suffix.is_none() {
            conversations::start(&app, identity, principal.as_deref(), requested, &body).await
        } else {
            None
        };
    if !preview && model_endpoint && app.server.is_some() && pin.is_none() {
        *trace = Trace::begin(&snapshot, requested, &targets);
    }
    for pos in 0..targets.len() {
        if app.server.is_some() && pos >= group_end {
            let first = &targets[pos];
            group_end = pos
                + targets[pos..]
                    .iter()
                    .take_while(|t| {
                        t.model == first.model && providers[t.index].id == providers[first.index].id
                    })
                    .count();
            if let Err(e) =
                accounts::order(&app, &snapshot, &mut targets[pos..group_end], pos > 0).await
            {
                return internal(e);
            }
        }
        let t = &targets[pos];
        let provider = &providers[t.index];
        let allowance = client_usage.then(|| {
            if provider.format == Format::Anthropic
                && (provider.id.starts_with("anthropic-compatible-cc-")
                    || provider.id == "agentrouter")
            {
                usage::allowance(&snapshot.settings)
            } else {
                0
            }
        });
        if !preview
            && model_endpoint
            && app.server.is_some()
            && let Some(p) = &policy
            && p.token_limits
            && let Some(denial) =
                quota::tokens::check(&app, &p.id, Some(&provider.id), &t.model).await
        {
            // A key-specific limit must never cool down the shared provider account.
            if let Some(tr) = trace.as_mut() {
                tr.record(pos, Some(Skip::Quota));
            }
            last = Some(denial);
            continue;
        }
        if model_endpoint
            && let (Some(server), Some(connection)) = (&app.server, &provider.connection)
            && server
                .model_locks
                .lock()
                .await
                .active(&provider.id, connection, &t.model)
        {
            if let Some(tr) = trace.as_mut() {
                tr.record(pos, Some(Skip::Lockout));
            }
            locked = true;
            continue;
        }
        if app.shared.is_some()
            && app.server.is_none()
            && !matches!(endpoint, "messages" | "chat/completions" | "responses")
        {
            let custom = provider.id.starts_with("openai-compatible-");
            if custom {
                let host = reqwest::Url::parse(&provider.base)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_owned));
                if !matches!(host.as_deref(), Some("localhost" | "127.0.0.1")) {
                    continue;
                }
            } else if !provider.models.contains_key(&t.model) {
                continue;
            }
        }
        let kiro = provider.kiro_profile.as_deref();
        let (path, conversion) = match (endpoint, provider.format) {
            ("chat/completions" | "messages", _) if kiro.is_some() => (endpoint, None),
            _ if kiro.is_some() => {
                if let Some(tr) = trace.as_mut() {
                    tr.record(pos, Some(Skip::Unavailable));
                }
                continue;
            }
            ("responses", Format::Openai)
                if app.server.is_some()
                    && !provider.responses_only
                    && provider.id.starts_with("openai-compatible-") =>
            {
                ("chat/completions", None)
            }
            ("chat/completions", Format::Anthropic) => ("messages", Some(Format::Anthropic)),
            ("messages", Format::Openai) => ("chat/completions", Some(Format::Openai)),
            ("messages", Format::Anthropic) => (endpoint, None),
            (_, Format::Anthropic) => continue,
            _ => (endpoint, None),
        };
        let protocol = match endpoint {
            "messages" => "claude",
            "responses" => "openai-responses",
            _ => "openai",
        };
        let options = provider.compat.get(&t.model).unwrap_or(&Value::Null);
        let mut source = body.clone();
        if !preview
            && summary.is_none()
            && !compression_header.is_empty()
            && matches!(endpoint, "chat/completions" | "messages" | "responses")
        {
            source = compression::apply_chat(
                &app,
                source,
                &compression_header,
                &provider.id,
                &t.model,
                principal.as_deref(),
                no_log,
            )
            .await;
        }
        let responses_chat = endpoint == "responses" && path == "chat/completions";
        if responses_chat {
            source = match translate::responses::chat(source) {
                Ok(v) => v,
                Err(e) => return bad(e),
            };
        }
        if endpoint == "chat/completions" || responses_chat {
            translate::compat::normalize(&mut source, options, protocol);
        }
        let mut payload = match conversion {
            Some(format) => match translate::request(&source, format) {
                Ok(p) => p,
                Err(e) => {
                    return if app.shared.is_some() && last.is_none() {
                        unsupported()
                    } else {
                        bad(e)
                    };
                }
            },
            None => source,
        };
        if path == "chat/completions" && endpoint == "messages" {
            translate::compat::normalize(&mut payload, options, protocol);
        }
        payload["model"] = json!(t.model);
        if app.server.is_some() {
            preferences::apply(&snapshot.settings, &mut payload, path);
            if matches!(path, "chat/completions" | "responses" | "messages")
                && !snapshot.reasoning.is_empty()
            {
                if let Some(rule) = reasoning_rule.as_ref() {
                    reasoning::apply(&mut payload, rule, path)
                }
                if let Some(conn) = provider.connection.as_deref()
                    && let Some(rule) =
                        reasoning::route(&snapshot, requested, &body, policy.as_ref(), Some(conn))
                {
                    reasoning::apply(&mut payload, &rule, path)
                }
            }
            if matches!(path, "chat/completions" | "messages" | "responses")
                && let Some(rules) = snapshot.settings.get("payloadRules")
            {
                crate::payload::apply(rules, &mut payload, &t.model, &provider.id, protocol);
                if let Some(key) = &policy
                    && let Some(model) = payload["model"].as_str()
                    && model != t.model
                    && !key.allows(&format!("{}/{}", provider.alias, model))
                {
                    return error(StatusCode::FORBIDDEN, "Model not allowed");
                }
            }
            if matches!(path, "chat/completions" | "messages" | "responses")
                && let Some(config) = snapshot
                    .filters
                    .get(&provider.id)
                    .or_else(|| snapshot.filters.get(&provider.alias))
            {
                provider_options::filter(config, &provider.id, &t.model, &mut payload);
            }
            if kiro.is_none() {
                cache::prompt(&snapshot.settings, &mut payload, path, &provider.id);
            }
        }
        if let Some(model) = provider.models.get(&t.model) {
            for field in &model.omit {
                payload.as_object_mut().unwrap().remove(field);
            }
        }
        if provider.responses_only && path != "responses" {
            if let Some(tr) = trace.as_mut() {
                tr.record(pos, Some(Skip::Unavailable));
            }
            continue;
        }
        if let Some(relay) = &handoff {
            relay.inject(provider, &mut payload, path)
        }
        let openrouter_stt = provider.id == "openrouter" && path == "audio/transcriptions";
        if openrouter_stt && let Err(resp) = transcription::prepare(&mut payload, &fields) {
            return *resp;
        }
        if provider.id == "openrouter"
            && let Some(response) = openrouter::apply(
                &mut payload,
                path,
                provider.openrouter_preset.as_deref(),
                snapshot.settings.get("openRouterRouting"),
            )
        {
            return response;
        }
        if let Some(c) = tags.as_mut() {
            c.model(&t.model);
        }
        let pending = match cache
            .lookup(
                &app,
                &snapshot.settings,
                provider,
                endpoint,
                &body,
                &payload,
            )
            .await
        {
            Ok(p) => p,
            Err(response) => {
                // A cached reply completes this step without an upstream send.
                if let Some(tr) = trace.as_mut()
                    && response
                        .extensions()
                        .get::<cache::CachedProvider>()
                        .is_some()
                {
                    tr.record(pos, None);
                }
                return conversations::stamp(
                    usage::client_response(response, allowance, tags),
                    conversation.as_deref(),
                );
            }
        };
        let (client, egress) = match egress::client(
            &app,
            provider,
            requested,
            policy.as_ref().and_then(|p| p.restrictions.proxy.clone()),
            proxy_session.clone(),
        )
        .await
        {
            Ok(pair) => pair,
            Err(e) => return internal(e),
        };
        let url_path = if let Some(profile) = kiro {
            payload = match kiro::request(&payload, &t.model, profile) {
                Ok(v) => v,
                Err(e) => return bad(e),
            };
            "generateAssistantResponse"
        } else if matches!(path, "chat/completions" | "messages") {
            provider
                .chat_path
                .as_deref()
                .unwrap_or(path)
                .trim_start_matches('/')
        } else {
            path
        };
        let mut headers = provider.headers.clone();
        if let Some(config) = provider.compat.get(&t.model) {
            match providers::models::extra_headers(config, protocol) {
                Ok(extra) => headers.extend(extra),
                Err(e) => return bad(e),
            }
        }
        let mut base = provider.base.clone();
        let chatgpt_plan = app.server.is_some()
            && provider.responses_only
            && provider.id == "chatgpt"
            && provider.base == "https://api.openai.com/v1";
        if chatgpt_plan {
            if suffix.is_some() || path != "responses" || !chatgpt::prepare(&mut payload, &t.model)
            {
                return bad("Invalid ChatGPT request or unsupported tools");
            }
            headers.insert(
                header::ACCEPT,
                HeaderValue::from_static("text/event-stream"),
            );
            headers.insert(header::USER_AGENT, HeaderValue::from_static("OmniRoute"));
            if let Some(port) = fixture_port {
                base = format!("http://127.0.0.1:{}/api.openai.com/v1", port.0);
            }
        }
        let req = client
            .post(format!(
                "{}/{url_path}{}",
                base,
                suffix
                    .filter(|_| path == "responses")
                    .map(|s| format!("/{s}"))
                    .unwrap_or_default()
            ))
            .headers(headers);
        let req = if kiro.is_some() {
            req.header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        } else {
            req
        };
        let req = if fields.is_empty() || openrouter_stt {
            req.json(&payload)
        } else {
            match form(&t.model, &fields) {
                Ok(f) => req.multipart(f),
                Err(e) => return bad(e),
            }
        };
        let start = Instant::now();
        let permit = if let (Some(server), Some(id)) = (&app.server, &provider.connection)
            && matches!(
                path,
                "chat/completions" | "messages" | "responses" | "completions"
            ) {
            match server
                .pace
                .acquire(
                    id,
                    provider.paced,
                    snapshot.settings.get("rateLimitDefaults"),
                )
                .await
            {
                Ok(p) => p,
                Err(_) => {
                    if let Some(tr) = trace.as_mut() {
                        tr.record(pos, Some(Skip::Concurrency));
                    }
                    return error(StatusCode::TOO_MANY_REQUESTS, "Provider queue timeout");
                }
            }
        } else {
            None
        };
        let ticket = if let Some(server) = &app.server
            && model_endpoint
        {
            match server
                .admission
                .acquire(provider, &t.model, &snapshot.settings)
                .await
            {
                Ok(ticket) => ticket,
                Err(err) => {
                    if let Some(tr) = trace.as_mut() {
                        tr.record(pos, Some(Skip::Concurrency));
                    }
                    return error(StatusCode::TOO_MANY_REQUESTS, err);
                }
            }
        } else {
            None
        };
        if let Some(tr) = trace.as_mut() {
            tr.record(pos, None);
        }
        let live = app
            .server
            .as_ref()
            .filter(|_| !no_log && !diagnostic)
            .and_then(|s| {
                s.live.begin(
                    &provider.id,
                    &t.model,
                    pos,
                    trace
                        .as_ref()
                        .and_then(|tr| tr.call_target(pos))
                        .map(|c| c.name),
                )
            });
        let upstream = req.send().await;
        drop(permit);
        let status = match &upstream {
            Ok(r) => r.status(),
            Err(e) if e.is_timeout() => StatusCode::GATEWAY_TIMEOUT,
            Err(_) => StatusCode::BAD_GATEWAY,
        };
        if let Some(request) = live {
            request.finish(status);
        }
        let retry_after = upstream
            .as_ref()
            .ok()
            .and_then(|r| r.headers().get("retry-after"))
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let result = match upstream {
            Err(_) => error(status, "Upstream connection failed"),
            Ok(_) if status.is_redirection() => {
                error(StatusCode::BAD_GATEWAY, "Upstream redirected request")
            }
            Ok(r) if status.is_success() && chatgpt_plan && !stream => chatgpt::collect(r).await,
            Ok(r) if status.is_success() && endpoint == "images/edits" && app.server.is_some() => {
                let response = relay(r);
                if response.headers().contains_key(header::CONTENT_ENCODING) {
                    response
                } else {
                    let (parts, body) = response.into_parts();
                    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024 * 1024).await else {
                        return error(StatusCode::BAD_GATEWAY, "Invalid image edit response");
                    };
                    if let Ok(mut value) = serde_json::from_slice::<Value>(&bytes)
                        && value["data"].is_array()
                        && !value["created"].is_number()
                    {
                        value["created"] = json!(routing::timestamp());
                        Response::from_parts(parts, Body::from(value.to_string()))
                    } else {
                        Response::from_parts(parts, Body::from(bytes))
                    }
                }
            }
            Ok(r) if status.is_success() && kiro.is_some() => {
                kiro::response(r, &t.model, stream, endpoint == "messages").await
            }
            Ok(r) if status.is_success() && responses_chat => {
                translate::responses::reply(r, &t.model, stream).await
            }
            Ok(r) if status.is_success() && conversion.is_some() => {
                translate::response(r, conversion.unwrap(), &t.model, stream).await
            }
            Ok(r)
                if r.status().is_success()
                    && endpoint == "embeddings"
                    && (pin.is_some()
                        || (app.server.is_some() && config::registered_name(&provider.id))) =>
            {
                named_embedding(relay(r), pin.unwrap_or(&provider.id), requested).await
            }
            Ok(r) => relay(r),
        };
        let status = result.status();
        let (result, missing) = if model_endpoint
            && matches!(status.as_u16(), 400 | 401 | 404)
            && let (Some(server), Some(connection)) = (&app.server, &provider.connection)
            && !result.headers().contains_key(header::CONTENT_ENCODING)
        {
            let (response, missing) = inspect_model_error(result).await;
            if missing {
                server
                    .model_locks
                    .lock()
                    .await
                    .missing(&provider.id, connection, &t.model);
            }
            (response, missing)
        } else {
            (result, false)
        };
        if app.server.is_some()
            && let Some(conn) = &provider.connection
        {
            resilience::observe(&app, conn.clone(), status, retry_after).await;
        }
        if let Some(entry) = egress
            && !no_log
        {
            egress::log(
                &app,
                entry,
                provider,
                status.as_u16(),
                start.elapsed().as_millis() as u64,
            )
            .await;
        }
        if app.shared.is_none() {
            app.store
                .record(
                    provider.id.clone(),
                    t.model.clone(),
                    status.as_u16(),
                    start.elapsed().as_millis() as u64,
                )
                .await;
        }
        if snapshot.combos.iter().any(|c| c.name == requested) {
            *app.counters.lock().await.used.entry(t.clone()).or_default() += 1;
        }
        let retry = missing
            || matches!(
                status.as_u16(),
                401 | 403 | 408 | 409 | 425 | 429 | 500..=599
            );
        let call_id = conversation
            .as_ref()
            .filter(|_| !retry || pos + 1 == targets.len())
            .map(|t| t.call.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let result = if let Some(connection) = &provider.connection {
            let measure =
                model_endpoint && status == StatusCode::OK && app.server.is_some() && !no_log;
            let attempt = usage::Attempt {
                combo: trace.as_ref().and_then(|tr| tr.call_target(pos)),
                _ticket: ticket,
                run_hash: run_hash.clone(),
                conversation: conversation.clone(),
                context_tag: session.clone(),
                context_counts: if measure {
                    usage::context::measure(&payload)
                } else {
                    None
                },
                billing_team: policy.as_ref().and_then(|p| p.billing_team.clone()),
                call_id: call_id.clone(),
                attempt: pos,
                details: (app.server.is_some()
                    && reports::pipeline_enabled(
                        snapshot.settings.get("call_log_pipeline_enabled"),
                    )
                    && !no_log
                    && fields.is_empty())
                .then(|| {
                    usage::Details::new(
                        &body,
                        &payload,
                        conversion.is_none() && !responses_chat && kiro.is_none(),
                    )
                }),
                native: app.server.is_some(),
                source: match endpoint {
                    "messages" => "claude",
                    "responses" => "openai-responses",
                    _ => "openai",
                }
                .into(),
                target: match path {
                    _ if kiro.is_some() => "kiro",
                    "messages" => "claude",
                    "responses" => "openai-responses",
                    _ => "openai",
                }
                .into(),
                private: no_log,
                path: format!("/v1/{endpoint}"),
                requested: requested.to_owned(),
                alias: provider.alias.clone(),
                key: policy.as_ref().map(|p| (p.id.clone(), p.name.clone())),
                connection: connection.clone(),
                provider: provider.id.clone(),
                model: t.model.clone(),
                start,
            };
            if retry && pos + 1 < targets.len() {
                attempt.retried(app.store.clone(), status.as_u16()).await;
                result
            } else {
                attempt.observe(app.store.clone(), result)
            }
        } else {
            result
        };
        if !retry || pos + 1 == targets.len() {
            let mut response = if let Some(entry) = pending {
                entry.wrap(app.clone(), result)
            } else {
                result
            };
            if provider.connection.is_some() && !no_log {
                response.extensions_mut().insert(mcp::RouteInfo {
                    call_id,
                    attempt: pos,
                    provider: provider.id.clone(),
                    model: t.model.clone(),
                });
            }
            if status.is_success()
                && let Some(relay) = handoff
            {
                relay.complete(&app, provider, &t.model, &body, policy.clone());
            }
            return conversations::stamp(
                usage::client_response(response, allowance, tags),
                conversation.as_deref(),
            );
        }
        last = Some(result);
    }
    last.unwrap_or_else(|| {
        if locked {
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Model temporarily unavailable",
            )
        } else {
            unsupported()
        }
    })
}

// Inspect small error responses only. Replay the exact bytes, including the
// unconsumed tail when a chunked error turns out to exceed the inspection cap.
async fn inspect_model_error(response: Response) -> (Response, bool) {
    use futures_util::StreamExt;
    let (parts, body) = response.into_parts();
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(data) if bytes.len() + data.len() <= 128 * 1024 => bytes.extend_from_slice(&data),
            other => {
                let first = futures_util::stream::iter([Ok(Bytes::from(bytes)), other]);
                return (
                    Response::from_parts(parts, Body::from_stream(first.chain(stream))),
                    false,
                );
            }
        }
    }
    let missing = resilience::model_locks::model_not_found(parts.status, &bytes);
    (Response::from_parts(parts, Body::from(bytes)), missing)
}
async fn named_embedding(response: Response, provider: &str, requested: &str) -> Response {
    if response.headers().contains_key(header::CONTENT_ENCODING) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024 * 1024).await else {
        return error(StatusCode::BAD_GATEWAY, "Invalid embeddings response");
    };
    let Ok(mut json) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if json["data"].is_array() {
        let prefix = format!("{provider}/");
        let model = requested.strip_prefix(&prefix).unwrap_or(requested);
        json["model"] = json!(format!("{prefix}{model}"));
        return Response::from_parts(parts, Body::from(json.to_string()));
    }
    Response::from_parts(parts, Body::from(bytes))
}
fn relay(r: reqwest::Response) -> Response {
    let mut builder = Response::builder().status(r.status());
    for (name, v) in r.headers() {
        if matches!(
            name.as_str(),
            "content-type"
                | "content-encoding"
                | "cache-control"
                | "x-request-id"
                | "retry-after"
                | "content-disposition"
        ) || name.as_str().starts_with("x-ratelimit-")
        {
            builder = builder.header(name, v);
        }
    }
    builder.body(Body::from_stream(r.bytes_stream())).unwrap()
}

#[tokio::test]
async fn chunked_model_error_is_forwarded_without_truncation() {
    let data = [
        Bytes::from(vec![1; 64000]),
        Bytes::from(vec![2; 70000]),
        Bytes::from(vec![3; 4000]),
    ];
    let expected = data.concat();
    let stream = futures_util::stream::iter(data.map(Ok::<_, std::io::Error>));
    let response = Response::builder()
        .status(404)
        .header("x-request-id", "fixture")
        .body(Body::from_stream(stream))
        .unwrap();
    let (response, missing) = inspect_model_error(response).await;
    assert!(!missing);
    assert_eq!(response.status(), 404);
    assert_eq!(response.headers()["x-request-id"], "fixture");
    assert_eq!(
        axum::body::to_bytes(response.into_body(), expected.len())
            .await
            .unwrap(),
        expected
    );
}
