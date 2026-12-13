// Each inbound chat claims a conversation once. Provider retries share its
// correlation id, while every completed attempt still has a distinct log id.
mod tracker;
mod turns;
mod view;
use super::*;
use rusqlite::{Connection, params};
use std::sync::Mutex;
pub(crate) use tracker::Identity;
use uuid::Uuid;

pub(crate) type Pending = Arc<Mutex<Vec<(String, String)>>>;
pub(crate) struct Tracked {
    pub id: String,
    pub call: String,
    active: Pending,
}
impl Drop for Tracked {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.active.lock() {
            pending.retain(|(_, call)| call != &self.call);
        }
    }
}

pub(crate) async fn start(
    app: &App,
    identity: Identity,
    owner: Option<&str>,
    model: &str,
    body: &Value,
) -> Option<Arc<Tracked>> {
    let server = app.server.as_ref()?;
    if std::env::var("OMNIROUTE_DISABLE_CONVERSATION_TRACKING").as_deref() == Ok("1") {
        return None;
    }
    let plan = tracker::Plan::new(identity, owner, model, body);
    let call = Uuid::new_v4().to_string();
    let active = server.conversations.clone();
    let result = app
        .store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let id = plan.record(&tx, &call)?;
            tx.commit()?;
            if let Ok(mut pending) = active.lock() {
                pending.push((id.clone(), call.clone()));
            }
            Ok(Arc::new(Tracked { id, call, active }))
        })
        .await;
    if result.is_err() {
        eprintln!("Conversation tracking unavailable, continuing chat");
    }
    result.ok()
}

pub(crate) fn stamp(mut response: Response, tracked: Option<&Tracked>) -> Response {
    if let Some(id) = tracked.and_then(|t| t.id.parse().ok()) {
        response.headers_mut().insert("x-conversationid", id);
    }
    response
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/conversations", get(view::list))
        .route("/api/conversations/{id}", get(view::detail))
        .route("/api/conversations/{id}/tree", get(view::tree))
}
