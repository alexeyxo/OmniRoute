//! Request-scoped routing decisions. Only the compact metadata below survives
//! the request. Provider objects, headers, credentials, payloads and errors
//! never enter the history.
use super::*;
use axum::extract::Path;
use routing::{Combo, Target};
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex as StdMutex,
    time::Instant,
};

const LIMIT: usize = 2000;
const MAX_EVENTS: usize = 512;
const TTL: Duration = Duration::from_secs(30 * 60);
const HEADER: &str = "x-omniroute-combo-trace";

#[derive(Default)]
pub(crate) struct History(StdMutex<VecDeque<(Instant, Arc<Trace>)>>);

impl History {
    fn store(&self, trace: Trace) {
        let mut records = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        // Completion order need not match creation order.
        if now.duration_since(trace.started) > TTL {
            return;
        }
        while records.len() >= LIMIT
            || records
                .front()
                .is_some_and(|(end, _)| now.duration_since(*end) > TTL)
        {
            records.pop_front();
        }
        records.push_back((now, Arc::new(trace)));
    }
    fn lookup(&self, id: &str) -> Option<Arc<Trace>> {
        let mut records = self.0.lock().unwrap_or_else(|e| e.into_inner());
        while records
            .front()
            .is_some_and(|(time, _)| time.elapsed() > TTL)
        {
            records.pop_front();
        }
        records
            .iter()
            .rev()
            .find(|(_, t)| t.invocation_id == id && t.started.elapsed() <= TTL)
            .map(|(_, t)| t.clone())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Trace {
    invocation_id: String,
    created_at: i64,
    combo_name: String,
    strategy: Value,
    decisions: Vec<Decision>,
    auto_evaluation: Option<()>,
    terminal: Value,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
    #[serde(skip)]
    started: Instant,
    #[serde(skip)]
    steps: Vec<Step>,
}

pub(crate) struct CallTarget {
    pub name: String,
    pub execution_key: String,
    pub step_id: String,
}
struct Step {
    leaf: String,
    id: String,
    target: String,
    decided: bool,
}
#[derive(Serialize)]
struct Decision {
    step: String,
    target: String,
    decision: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    ts: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum Skip {
    Quota,
    Lockout,
    Unavailable,
    Concurrency,
}
impl Skip {
    fn name(self) -> &'static str {
        match self {
            Self::Quota => "quota_cutoff",
            Self::Lockout => "model_lockout",
            Self::Unavailable => "availability",
            Self::Concurrency => "concurrency_cap",
        }
    }
}

fn collect_steps(
    snapshot: &Snapshot,
    combo: &Combo,
    path: &str,
    depth: usize,
    steps: &mut HashMap<Target, (String, String, String)>,
) {
    if depth > 3 || !combo.is_active {
        return;
    }
    for (index, entry) in combo.models.iter().enumerate() {
        let name = entry.pair().0;
        let nested = snapshot.combos.iter().find(|c| c.name == name);
        let id = entry.step_id(&combo.name, index, nested.is_some());
        let step = if path.is_empty() {
            id.clone()
        } else {
            format!("{path}>{id}")
        };
        if let Some(child) = nested {
            collect_steps(snapshot, child, &step, depth + 1, steps);
        } else {
            let mut model = name;
            for _ in 0..4 {
                let Some(alias) = snapshot.routes.aliases.get(model) else {
                    break;
                };
                model = alias;
            }
            if let Ok(target) = snapshot.routes.target(model, None) {
                steps
                    .entry(target)
                    .or_insert_with(|| (step, id, name.to_owned()));
            }
        }
    }
}

impl Trace {
    pub(crate) fn call_target(&self, index: usize) -> Option<CallTarget> {
        let step = self.steps.get(index)?;
        Some(CallTarget {
            name: self.combo_name.clone(),
            execution_key: step.id.clone(),
            step_id: step.leaf.clone(),
        })
    }

    pub(crate) fn begin(snapshot: &Snapshot, name: &str, targets: &[Target]) -> Option<Self> {
        let combo = snapshot.combos.iter().find(|c| c.name == name)?;
        let mut by_target = HashMap::new();
        collect_steps(snapshot, combo, "", 0, &mut by_target);
        let steps = targets
            .iter()
            .take(MAX_EVENTS)
            .enumerate()
            .map(|(index, t)| {
                let (id, leaf, target) = by_target.remove(t).unwrap_or_else(|| {
                    let provider = &snapshot.routes.providers[t.index];
                    let target = format!("{}/{}", provider.alias, t.model);
                    let key = crate::admin::step_id(name, "model", index, &target);
                    (key.clone(), key, target)
                });
                Step {
                    leaf,
                    id,
                    target,
                    decided: false,
                }
            })
            .collect();
        Some(Self {
            invocation_id: format!("combo-{}", uuid::Uuid::new_v4()),
            created_at: chrono::Utc::now().timestamp_millis(),
            combo_name: combo.name.clone(),
            strategy: combo.strategy_name(),
            decisions: Vec::new(),
            auto_evaluation: None,
            terminal: Value::Null,
            truncated: targets.len() > MAX_EVENTS,
            started: Instant::now(),
            steps,
        })
    }

    pub(crate) fn record(&mut self, index: usize, skip: Option<Skip>) {
        self.event(
            index,
            if skip.is_some() {
                "skipped_before_dispatch"
            } else {
                "dispatched"
            },
            skip,
        );
    }
    fn event(&mut self, index: usize, decision: &'static str, skip: Option<Skip>) {
        if self.decisions.len() >= MAX_EVENTS {
            self.truncated = true;
            return;
        }
        let Some(step) = self.steps.get_mut(index) else {
            self.truncated = true;
            return;
        };
        step.decided = true;
        self.decisions.push(Decision {
            step: step.id.clone(),
            target: step.target.clone(),
            decision,
            reason: skip.map(Skip::name),
            ts: chrono::Utc::now().timestamp_millis(),
        });
    }
    pub(crate) fn finish(mut self, history: &History, response: &mut Response) {
        for i in 0..self.steps.len() {
            if !self.steps[i].decided {
                self.event(i, "not_reached", None);
            }
        }
        self.steps = vec![];
        self.terminal = json!({"status":response.status().as_u16(),"errorClass":null});
        response
            .headers_mut()
            .insert(HEADER, self.invocation_id.parse().unwrap());
        history.store(self);
    }
}

pub(crate) async fn read(State(app): State<App>, Path(id): Path<String>) -> Response {
    let Some(server) = &app.server else {
        return unsupported();
    };
    if !id.starts_with("combo-") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Invalid invocation id"})),
        )
            .into_response();
    }
    match server.combo_traces.lookup(&id) {
        Some(trace) => Json(trace.as_ref()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"Combo trace not found or expired"})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn trace(n: usize) -> Trace {
        Trace {
            invocation_id: format!("combo-{n}"),
            created_at: chrono::Utc::now().timestamp_millis(),
            combo_name: "test".into(),
            strategy: json!("priority"),
            decisions: vec![],
            auto_evaluation: None,
            terminal: Value::Null,
            truncated: false,
            started: Instant::now(),
            steps: vec![],
        }
    }
    #[test]
    fn expired_and_evicted_invocations_are_unavailable() {
        let history = History::default();
        let mut expired = trace(0);
        expired.started -= TTL + Duration::from_secs(1);
        history.store(expired);
        assert!(history.lookup("combo-0").is_none());
        for i in 1..=LIMIT + 1 {
            history.store(trace(i));
        }
        assert!(history.lookup("combo-1").is_none());
        assert!(history.lookup("combo-2").is_some());
        assert_eq!(history.0.lock().unwrap().len(), LIMIT);
    }
    #[test]
    fn cap_does_not_hide_the_final_status() {
        let mut tr = trace(1);
        tr.steps = (0..MAX_EVENTS + 1)
            .map(|n| Step {
                leaf: n.to_string(),
                id: n.to_string(),
                target: "lab/a".into(),
                decided: false,
            })
            .collect();
        tr.record(0, Some(Skip::Lockout));
        tr.record(1, None);
        let history = History::default();
        let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
        tr.finish(&history, &mut response);
        let stored = history
            .lookup(response.headers()[HEADER].to_str().unwrap())
            .unwrap();
        assert!(stored.truncated);
        assert_eq!(stored.decisions.len(), MAX_EVENTS);
        assert_eq!(stored.decisions[0].reason, Some("model_lockout"));
        assert_eq!(stored.decisions.last().unwrap().decision, "not_reached");
        assert_eq!(stored.terminal["status"], 503);
    }
}
