use super::*;
fn announced(body: &Value) -> Option<&str> {
    let name = CATALOG["protocol"]["tool"].as_str()?;
    body["tools"]
        .as_array()?
        .iter()
        .flat_map(|t| [t["name"].as_str(), t["function"]["name"].as_str()])
        .flatten()
        .find(|tool| {
            tool.strip_suffix(name)
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(['_', '.', ':', '/']))
        })
}

fn contains(messages: &[Value], marker: &str) -> bool {
    messages.iter().any(|m| {
        let content = &m["content"];
        content.as_str().is_some_and(|s| s.contains(marker))
            || content.as_array().is_some_and(|a| {
                a.iter()
                    .any(|p| p["text"].as_str().is_some_and(|s| s.contains(marker)))
            })
    })
}

// The note is a post-pass, so no compression step can rewrite it. A replay
// with an existing note is idempotent, including multipart system messages.
pub(in crate::compression) fn annotate(body: &mut Value) {
    let Some(messages) = body["messages"].as_array() else {
        return;
    };
    let tool = announced(body);
    if !(tool.is_some() && contains(messages, "[CCR retrieve hash=")
        || contains(messages, "[dedup:ref sha="))
        || contains(messages, "[CCR protocol]")
    {
        return;
    }
    let templates = &CATALOG["protocol"];
    let note = if let Some(name) = tool {
        templates["ccr"]
            .as_str()
            .unwrap()
            .replace(templates["tool"].as_str().unwrap(), name)
    } else {
        templates["dedup"].as_str().unwrap().into()
    };
    body["messages"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"role":"system","content":note}));
}

fn visit(body: &mut Value, mut handle: impl FnMut(&mut Value)) {
    let field = if body["messages"].is_array() {
        "messages"
    } else {
        "input"
    };
    if field == "input" && body[field].is_string() {
        handle(&mut body[field]);
        return;
    }
    let Some(messages) = body.get_mut(field).and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages {
        if matches!(msg["role"].as_str(), Some("system" | "developer" | "tool"))
            || field == "input"
                && matches!(
                    msg["type"].as_str(),
                    Some(
                        "function_call_output"
                            | "custom_tool_call_output"
                            | "local_shell_call_output"
                            | "apply_patch_call_output"
                    )
                )
        {
            continue;
        }
        match msg.get_mut("content") {
            Some(v @ Value::String(_)) => handle(v),
            Some(Value::Array(parts)) => {
                for part in parts {
                    if part["type"] == "text" && part["text"].is_string() {
                        handle(&mut part["text"])
                    }
                }
            }
            _ => {}
        }
    }
}
struct Candidate {
    key: Key,
    block: Block,
    replacement: String,
}
fn candidate(text: &str, owner: &str, min: f64, now: i64) -> Option<Candidate> {
    if text.len() > MAX_BLOCK || (text.len() as f64) < min {
        return None;
    }
    let chars = text.encode_utf16().count();
    if (chars as f64) < min {
        return None;
    }
    let key = Key::of(owner, text);
    let mut units = 0;
    let preview: String = text
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 200
        })
        .collect();
    let replacement = format!("{}… {}", preview.trim_end(), key.marker(chars));
    if replacement.encode_utf16().count() >= chars {
        return None;
    }
    Some(Candidate {
        key,
        block: Block::new(text, "compression", "text/plain", DEFAULT_TTL, now),
        replacement,
    })
}

pub(in crate::compression) async fn apply(app: &App, body: &mut Value, cfg: &Value, owner: &str) {
    let Some(server) = app.server.as_ref() else {
        return;
    };
    if announced(body).is_none() {
        return;
    }
    let min = cfg["minChars"].as_f64().unwrap_or(600.);
    let factor = cfg["retrievalRampFactor"]
        .as_f64()
        .or_else(|| {
            std::env::var("COMPRESSION_CCR_RETRIEVAL_RAMP_FACTOR")
                .ok()?
                .parse()
                .ok()
        })
        .filter(|n| n.is_finite() && *n >= 1.)
        .unwrap_or(2.);
    let owner = owner.to_owned();
    let mut source = body.clone();
    // Hash and measure off the SQLite thread. Record positions so we never
    // emit a reference unless this particular block was accepted.
    let Ok((candidates, rejected, owner)) = tokio::task::spawn_blocking(move || {
        let now = timestamp();
        let mut items = Vec::new();
        let mut index = 0;
        let mut total = 0;
        let mut rejected = 0;
        visit(&mut source, |slot| {
            let text = slot.as_str().unwrap_or_default();
            if text.len() > MAX_BLOCK {
                if text.encode_utf16().count() as f64 >= min {
                    rejected += 1;
                }
            } else if items.len() < ENTRIES
                && total + text.len() <= OWNER_LIMIT
                && let Some(c) = candidate(text, &owner, min, now)
            {
                total += text.len();
                items.push((index, c));
            }
            index += 1;
        });
        (items, rejected, owner)
    })
    .await
    else {
        return;
    };
    if candidates.is_empty() && rejected == 0 {
        return;
    }
    let blocks = server.ccr.clone();
    let Ok(changes) = app
        .store
        .run(move |db| {
            let mut state = blocks
                .0
                .lock()
                .map_err(|_| anyhow::anyhow!("CCR store unavailable"))?;
            state.expire(timestamp());
            if rejected > 0 {
                state.counters(&owner).rejected += rejected;
            }
            let mut changes = vec![];
            for (position, item) in candidates {
                let count = state.counts.get(&item.key).copied().unwrap_or_default();
                let threshold = (min * (1. + (factor - 1.) * count as f64)).round();
                if count >= 3 || (item.block.chars as f64) < threshold {
                    continue;
                }
                if state.save(db, &item.key, item.block).is_some() {
                    changes.push((position, item.replacement));
                }
            }
            Ok(changes)
        })
        .await
    else {
        return;
    };
    let mut index = 0;
    let mut changes = changes.into_iter().peekable();
    visit(body, |slot| {
        if let Some((_, text)) = changes.next_if(|(i, _)| *i == index) {
            *slot = Value::String(text);
        }
        index += 1;
    });
}
