// Model availability is per account and transient. Other models on the same
// connection remain usable, unlike an account-wide rate limit.
use super::*;
use axum::http::HeaderMap;
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

type Key = (String, String, String);
#[derive(Default)]
pub(crate) struct Locks(BTreeMap<Key, (Instant, i64)>);
fn key(provider: &str, connection: &str, model: &str) -> Key {
    (
        provider.into(),
        connection.into(),
        model.trim().to_lowercase(),
    )
}
impl Locks {
    pub(crate) fn active(&self, provider: &str, connection: &str, model: &str) -> bool {
        self.0
            .get(&key(provider, connection, model))
            .is_some_and(|(t, _)| *t > Instant::now())
    }
    pub(crate) fn missing(&mut self, provider: &str, connection: &str, model: &str) {
        let now = Instant::now();
        if self.0.len() >= 10000 {
            self.0.retain(|_, (until, _)| *until > now);
            if self.0.len() >= 10000
                && let Some((old, _)) = self.0.iter().min_by_key(|(_, (until, _))| *until)
            {
                self.0.remove(&old.clone());
            }
        }
        self.0.insert(
            key(provider, connection, model),
            (
                now + Duration::from_secs(120),
                chrono::Utc::now().timestamp_millis(),
            ),
        );
    }
    pub(super) fn clear_one(&mut self, provider: &str, id: &str, model: &str) -> bool {
        self.0
            .remove(&key(provider, id, model))
            .is_some_and(|(until, _)| until > Instant::now())
    }
    pub(super) fn list(&mut self) -> Value {
        self.snapshot(false)
    }
    pub(super) fn observations(&mut self) -> Value {
        self.snapshot(true)
    }
    fn snapshot(&mut self, with_time: bool) -> Value {
        let now = Instant::now();
        self.0.retain(|_, (until, _)| *until > now);
        let mut items:Vec<_>=self.0.iter().map(|((provider,connection,model),(until,started))|{let mut item=json!({
            "provider":provider,"model":model,"connectionId":connection,"reason":"model_not_found",
            "remainingMs":until.duration_since(now).as_millis(),"failureCount":1
        });
        if with_time{
            item["lockedAt"]=json!(chrono::DateTime::from_timestamp_millis(*started).map(|t|t.to_rfc3339_opts(chrono::SecondsFormat::Millis,true)));
            item["until"]=json!(*started+120000);
        }
        item}).collect();
        items.sort_by_key(|v| std::cmp::Reverse(v["remainingMs"].as_u64()));
        json!({"items":items})
    }
}

pub(crate) fn model_not_found(status: StatusCode, body: &[u8]) -> bool {
    static RESOURCE: LazyLock<regex::RegexSet> = LazyLock::new(|| {
        regex::RegexSet::new([
        r"(?i)\b(?:files?|file-[a-z0-9_-]+|input[_ -]?file|file[_ -]?id|item|response|vector[_ -]?store|upload)\b[^\n]{0,160}\b(?:not found|does not exist)\b",
        r"(?i)\b(?:not found|does not exist)\b[^\n]{0,160}\b(?:files?|input[_ -]?file|file[_ -]?id|item|response|vector[_ -]?store|upload)\b",
        r"(?i)\bno endpoints found that support\b|\bno allowed providers\b|\bno endpoints found\b[^\n]{0,160}\bmatching your data policy\b",
    ]).unwrap()
    });
    static REJECTED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\bmodel\b[^\n]{0,80}\bis not supported\b").unwrap()
    });
    let text = String::from_utf8_lossy(body);
    match status.as_u16() {
        404 => !RESOURCE.is_match(&text),
        400 | 401 => REJECTED.is_match(&text),
        _ => false,
    }
}

pub(super) async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    body: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let state = &app.server.as_ref().unwrap().model_locks;
    if method == Method::GET {
        return Json(state.lock().await.list()).into_response();
    }
    let raw = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!({}));
    let mut issues = vec![];
    if !raw.is_object() {
        issues.push(json!({"field":"","message":format!("Invalid input: expected object, received {}",cooldowns::received(&raw))}));
    } else {
        for (k, expected) in [
            ("provider", "string"),
            ("model", "string"),
            ("all", "boolean"),
        ] {
            if let Some(v) = raw.get(k)
                && cooldowns::received(v) != expected
            {
                issues.push(json!({"field":k,"message":format!("Invalid input: expected {expected}, received {}",cooldowns::received(v))}));
            }
        }
    }
    if !issues.is_empty() {
        return validation::invalid(issues);
    }
    let mut locks = state.lock().await;
    if raw["all"] == true {
        locks.0.clear();
        return Json(json!({"ok":true,"clearedAll":true})).into_response();
    }
    let provider = raw["provider"].as_str().unwrap_or_default().trim();
    let model = raw["model"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if provider.is_empty() || model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"provider and model are required"})),
        )
            .into_response();
    }
    let now = Instant::now();
    let mut removed = false;
    locks.0.retain(|(p, _, m), (until, _)| {
        if *until <= now {
            return false;
        }
        if p == provider && m == &model {
            removed = true;
            false
        } else {
            true
        }
    });
    Json(json!({"ok":true,"removed":removed})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locks_expire_separately_per_account_and_model() {
        let mut state = Locks::default();
        state.missing("p", "a", "GPT");
        state.missing("p", "b", "gpt");
        assert!(state.active("p", "a", "gpt"));
        assert!(!state.active("p", "a", "gpt-2"));
        assert!(!state.active("q", "a", "gpt"));
        state.0.insert(
            key("p", "a", "gpt"),
            (Instant::now() - Duration::from_millis(5), 0),
        );
        assert!(!state.active("p", "a", "gpt"));
        assert!(state.active("p", "b", "gpt"));
        let view = state.list();
        assert_eq!(view["items"].as_array().unwrap().len(), 1);
        assert_eq!(view["items"][0]["connectionId"], "b");
    }

    #[test]
    fn resource_and_preference_errors_do_not_disable_models() {
        for msg in [
            "vector_store does not exist",
            "item not found",
            "no allowed providers",
            "No endpoints found matching your data policy",
            "not found: input_file",
        ] {
            assert!(
                !model_not_found(StatusCode::NOT_FOUND, msg.as_bytes()),
                "{msg}"
            );
        }
        assert!(!model_not_found(StatusCode::UNAUTHORIZED, b"Invalid token"));
        assert!(model_not_found(
            StatusCode::UNAUTHORIZED,
            b"Model x is not supported"
        ));
    }
}
