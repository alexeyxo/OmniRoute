use super::*;
use Provider::*;

pub(super) fn map(provider: Provider, raw: &Value) -> &'static str {
    let s = raw.as_str().unwrap_or_default().to_ascii_lowercase();
    if provider == Cursor {
        match s.as_str() {
            "finished" => return "completed",
            "expired" => return "failed",
            _ => {}
        }
    }
    for (state, patterns) in [
        ("completed", &["completed", "done"][..]),
        ("failed", &["failed", "error"]),
        ("cancelled", &["cancelled", "canceled"]),
        ("running", &["running", "active", "executing"]),
        ("awaiting_approval", &["approval", "plan"]),
    ] {
        if patterns.iter().any(|p| s.contains(p)) {
            return state;
        }
    }
    "queued"
}

fn items(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn add(out: &mut Value, key: &str, value: Option<&Value>) {
    if let Some(v) = value {
        out[key] = v.clone()
    }
}
fn text(v: &Value) -> Option<&Value> {
    v.is_string().then_some(v)
}
fn present(v: &Value) -> Option<&Value> {
    nonempty(v).map(|_| v)
}

pub(super) fn generic(p: Provider, d: &Value) -> Value {
    let state = map(p, &d["status"]);
    let events = match p {
        Devin => "messages",
        Codex => "subagents",
        Cursor => "conversation",
        Jules => unreachable!(),
    };
    let activities=items(&d[events]).iter().map(|m|{
        let (kind,content,time)=match p{
            Devin=>("message",m["content"].as_str().unwrap_or("").to_owned(),nonempty(&m["created_at"])),
            Cursor=>("message",m["text"].as_str().unwrap_or("").to_owned(),nonempty(&m["createdAt"])),
            Codex=>("command",format!("Subagent: {} - {}",m["name"].as_str().unwrap_or("undefined"),m["status"].as_str().unwrap_or("undefined")),None),
            Jules=>unreachable!()
        };
        json!({"id":generate("act"),"type":kind,"content":content,"timestamp":time.map(str::to_owned).unwrap_or_else(now)})
    }).collect::<Vec<_>>();
    let mut response = json!({"status":state,"activities":activities,"error":if p==Codex && nonempty(&d["error"]).is_none(){&d["error_message"]}else{&d["error"]}});
    if state != "completed" {
        return response;
    }
    let mut result = json!({});
    match p {
        Devin if nonempty(&d["output"]).is_some() => {
            add(&mut result, "prUrl", d.get("pr_url"));
            result["summary"] = d["output"].clone();
            add(&mut result, "duration", d.get("duration"));
        }
        Cursor => {
            let target = &d["target"];
            add(
                &mut result,
                "prUrl",
                present(&target["prUrl"]).or_else(|| present(&target["url"])),
            );
            add(&mut result, "summary", text(&d["summary"]));
        }
        Codex if !d["result"].is_null() || nonempty(&d["pr_url"]).is_some() => {
            let r = &d["result"];
            add(
                &mut result,
                "prUrl",
                present(&d["pr_url"]).or_else(|| r.get("pr_url")),
            );
            add(&mut result, "commitMessage", r.get("commit_message"));
            add(&mut result, "summary", r.get("summary"));
            add(&mut result, "duration", d.get("elapsed_time"));
        }
        _ => return response,
    }
    response["result"] = result;
    response
}

fn jules_event(m: &Value) -> Value {
    let progress = &m["progressUpdated"];
    let (kind, content) = if !m["planGenerated"].is_null() {
        (
            "plan",
            items(&m["planGenerated"]["plan"]["steps"])
                .iter()
                .filter_map(|v| nonempty(&v["title"]))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    } else if !m["sessionCompleted"].is_null() {
        ("completion", "Session completed".into())
    } else if !m["planApproved"].is_null() {
        ("message", "Plan approved".into())
    } else {
        (
            "command",
            ["title", "description"]
                .iter()
                .filter_map(|k| nonempty(&progress[k]))
                .collect::<Vec<_>>()
                .join(": "),
        )
    };
    json!({"id":nonempty(&m["id"]).map(str::to_owned).unwrap_or_else(||uuid::Uuid::new_v4().to_string()),
        "type":kind,"content":content,"timestamp":nonempty(&m["createTime"]).map(str::to_owned).unwrap_or_else(now)})
}
pub(super) fn jules(d: &Value, events: &Value) -> Value {
    let events = items(events);
    let has = |k: &str| events.iter().any(|v| !v[k].is_null());
    let error = nonempty(&d["error"])
        .or_else(|| nonempty(&d["error"]["message"]))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let result = items(&d["outputs"]).iter().find_map(|item| {
        let pr = &item["pullRequest"];
        let mut result = json!({"prUrl":nonempty(&pr["url"])?});
        add(&mut result, "commitMessage", text(&pr["description"]));
        add(&mut result, "summary", text(&pr["title"]));
        Some(result)
    });
    let state = d["state"].as_str().unwrap_or_default().to_ascii_lowercase();
    let status = if result.is_some() || has("sessionCompleted") {
        "completed"
    } else if has("planGenerated") && !has("planApproved") {
        "awaiting_approval"
    } else if error.is_some() || state.contains("failed") || state.contains("error") {
        "failed"
    } else if state.contains("cancelled") || state.contains("canceled") {
        "cancelled"
    } else if state.contains("completed") || state.contains("done") {
        "completed"
    } else if state.contains("pending") || state.contains("queued") {
        "queued"
    } else if state.contains("running") || state.contains("active") || has("progressUpdated") {
        "running"
    } else {
        "queued"
    };
    json!({"status":status,"result":result,"error":error,"activities":events.iter().map(jules_event).collect::<Vec<_>>()})
}
