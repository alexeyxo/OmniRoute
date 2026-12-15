use super::*;
fn rank(v: &Value) -> Option<Value> {
    let text = |k: &str| v[k].as_str().filter(|s| !s.is_empty());
    let num = |k: &str, d: f64| {
        v.get(k)
            .map_or(Some(d), Value::as_f64)
            .filter(|n| (0.0..=1.0).contains(n))
    };
    let capability = num("capabilityScore", -1.)?;
    let health = num("healthScore", -1.)?;
    let allocation = match text("allocation")? {
        "deny" => 0.,
        "warn" => 0.85,
        "allow" => 1.,
        _ => return None,
    };
    let circuit = match text("circuit")? {
        "open" => 0.,
        "half_open" => 0.5,
        "closed" => 1.,
        _ => return None,
    };
    let quota = match text("quota")? {
        "exhausted" => 0.,
        "approaching_limit" => 0.65,
        "unavailable" => 0.9,
        "healthy" | "unknown" => 1.,
        _ => return None,
    };
    let ms = v
        .get("latencyMs")
        .map_or(Some(0.), Value::as_f64)
        .filter(|n| *n >= 0.)?;
    let latency = 1. - ms.min(30000.) / 50000.;
    let reliability = 1. - num("errorRate", 0.)?;
    let preference = num("modelPreference", 0.5)?;
    let cost = num("costPreference", 1.)?;
    let score = (capability
        * allocation
        * health
        * reliability
        * latency
        * preference
        * cost
        * quota
        * circuit
        * 1e6)
        .round()
        / 1e6;
    let mut reasons = vec![
        if capability >= 0.8 {
            "capability match"
        } else {
            "partial capability match"
        }
        .to_string(),
        if allocation == 1. {
            "allocation permitted"
        } else if allocation == 0. {
            "allocation denied"
        } else {
            "allocation permitted with warning"
        }
        .into(),
        if health >= 0.8 {
            "provider healthy"
        } else {
            "provider health degraded"
        }
        .into(),
        format!("circuit {}", text("circuit")?),
        if v["quota"] == "unknown" {
            "quota state unknown but not exhausted".into()
        } else {
            format!("quota {}", text("quota")?)
        },
    ];
    if v.get("latencyMs").is_some() {
        reasons.push(format!("latency {}ms", ms.round()))
    }
    if v.get("errorRate").is_some() {
        reasons.push(format!(
            "{}% recent errors",
            ((1. - reliability) * 100.).round()
        ))
    }
    Some(
        json!({"providerId":text("providerId")?,"modelId":text("modelId")?,"score":score,"eligible":score>0.,"reasons":reasons,"factors":{"capability":capability,"allocation":allocation,"health":health,"reliability":reliability,"latency":latency,"preference":preference,"cost":cost,"quota":quota,"circuit":circuit}}),
    )
}
pub(super) fn handle(_db: &Connection, i: &Input) -> Result<Response> {
    match i.path() {
        "omniroute/route/preview" => {
            let Some(mut list) = i.v["candidates"]
                .as_array()
                .filter(|a| (1..=100).contains(&a.len()))
                .and_then(|a| a.iter().map(rank).collect::<Option<Vec<_>>>())
            else {
                return fail(400, "Invalid routing candidates");
            };
            list.sort_by(|a, b| {
                b["score"]
                    .as_f64()
                    .partial_cmp(&a["score"].as_f64())
                    .unwrap()
            });
            ok(
                json!({"request":{"candidateCount":list.len()},"selected":list.iter().find(|v|v["eligible"]==true).map(|v|&v["providerId"]),"candidates":list,"liveRequestExecuted":false}),
            )
        }
        "guardrails/test" => {
            let payload = &i.v["input"];
            let disabled = i.v["disabledGuardrails"].as_array();
            if !(payload.is_string() || payload.is_object() || payload.is_array())
                || i.v
                    .get("disabledGuardrails")
                    .is_some_and(|_| disabled.is_none_or(|a| !a.iter().all(Value::is_string)))
            {
                return Ok(management::denied(
                    StatusCode::BAD_REQUEST,
                    "Invalid request body — expected { input: string | object | array, disabledGuardrails?: string[] }",
                ));
            }
            let mut results = vec![];
            let mut blocked = false;
            for guard in CATALOG["guardrails"].as_array().unwrap() {
                let k = &guard["name"];
                let skip = disabled.is_some_and(|a| a.contains(k));
                blocked =
                    !skip && k == "prompt-injection" && relay::guard::detections(&i.v).is_some();
                results.push(json!({"blocked":blocked,"guardrail":k,"meta":null,"modified":false,"skipped":skip,"stage":"pre"}));
                if blocked {
                    break;
                }
            }
            Ok((
                CORS,
                Json(json!({"blocked":blocked,"results":results,"payload":payload})),
            )
                .into_response())
        }
        "translator/transform-stream" => stream(i),
        _ => compression(i),
    }
}
fn stream(i: &Input) -> Result<Response> {
    let raw = i.text("rawSse");
    if raw.is_empty() || raw.encode_utf16().count() > 100000 {
        return status(
            400,
            json!({"success":false,"error":{"message":"Invalid request","details":[{"field":"rawSse","message":"Invalid input: expected string, received undefined"}]}}),
        );
    }
    let ts = chrono::Utc::now().timestamp_millis();
    let mut out = String::new();
    let mut seq = 0;
    let mut send = |name: &str, mut data: Value| {
        seq += 1;
        data["type"] = json!(name);
        data["sequence_number"] = seq.into();
        out.push_str(&format!("event: {name}\ndata: {data}\n\n"))
    };
    let mut response = json!({"id":format!("resp_{ts}"),"object":"response","created_at":ts/1000,"status":"in_progress","background":false,"error":null,"output":[]});
    let mut started = false;
    let mut content = String::new();
    let id = format!("msg_resp_{ts}_0");
    let mut calls = crate::translate::ToolCalls::default();
    let mut msg =
        json!({"type":"message","id":id,"status":"in_progress","role":"assistant","content":[]});
    for line in raw.lines().filter_map(|s| s.strip_prefix("data:")) {
        if line.trim() == "[DONE]" {
            break;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !started {
            started = true;
            send("response.created", json!({"response":response}));
            send("response.in_progress", json!({"response":response}))
        }
        let delta = &chunk["choices"][0]["delta"];
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            if content.is_empty() {
                send(
                    "response.output_item.added",
                    json!({"output_index":0,"item":msg}),
                );
                send(
                    "response.content_part.added",
                    json!({"output_index":0,"content_index":0,"item_id":id,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}),
                )
            }
            content.push_str(text);
            send(
                "response.output_text.delta",
                json!({"item_id":id,"output_index":0,"content_index":0,"delta":text,"logprobs":[]}),
            )
        }
        if delta["tool_calls"].is_array() {
            calls.add(&delta["tool_calls"])?
        }
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            response["usage"] = json!({"input_tokens":u["prompt_tokens"],"output_tokens":u["completion_tokens"],"total_tokens":u["total_tokens"]})
        }
    }
    let mut items = vec![];
    if !content.is_empty() {
        let part = json!({"text":content,"type":"output_text","annotations":[],"logprobs":[]});
        send(
            "response.output_text.done",
            json!({"item_id":id,"output_index":0,"content_index":0,"text":content,"logprobs":[]}),
        );
        send(
            "response.content_part.done",
            json!({"item_id":id,"output_index":0,"content_index":0,"part":part}),
        );
        msg["status"] = json!("completed");
        msg["content"] = json!([part]);
        send(
            "response.output_item.done",
            json!({"item":msg,"output_index":0}),
        );
        items.push(msg)
    }
    for call in calls.complete()? {
        let item = json!({"type":"function_call","status":"completed","call_id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"]});
        send(
            "response.output_item.done",
            json!({"item":item,"output_index":items.len()}),
        );
        items.push(item)
    }
    if response.get("usage").is_none() {
        response["usage"] = Value::Null;
    }
    response["output"] = json!(items);
    response["status"] = json!("completed");
    send("response.completed", json!({"response":response}));
    out.push_str("data: [DONE]\n\n");
    ok(json!({"success":true,"transformed":out}))
}
fn tokens(s: &str) -> usize {
    s.encode_utf16().count().div_ceil(4)
}
fn shrink(i: &Input, s: &str, engine: &str, tool: bool) -> String {
    if engine == "rtk" && tool {
        return crate::compression::rtk::inspect(&i.app.server.as_ref().unwrap().data, s)["text"]
            .as_str()
            .unwrap_or(s)
            .into();
    }
    if matches!(
        engine,
        "lite" | "standard" | "aggressive" | "ultra" | "caveman" | "headroom"
    ) {
        let mut out = vec![];
        for l in s.lines().map(str::trim_end) {
            if !l.is_empty() || out.last() != Some(&"") {
                out.push(l)
            }
        }
        return out.join("\n");
    }
    if matches!(engine, "session-dedup" | "ccr") {
        let mut seen = BTreeSet::new();
        return s
            .lines()
            .filter(|l| l.len() < 32 || seen.insert(*l))
            .collect::<Vec<_>>()
            .join("\n");
    }
    s.into()
}
fn compression(i: &Input) -> Result<Response> {
    let Some(messages) = i.v["messages"].as_array().filter(|a| {
        !a.is_empty()
            && a.iter().all(|m| {
                m["role"].is_string() && (m["content"].is_string() || m["content"].is_array())
            })
    }) else {
        return status(
            400,
            json!({"error":"Invalid request","details":[{"expected":"array","code":"invalid_type","path":["messages"],"message":"Invalid input: expected array, received undefined"}]}),
        );
    };
    let mut parts = messages
        .iter()
        .map(|m| {
            (
                m["role"].as_str().unwrap(),
                m["content"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| m["content"].to_string()),
            )
        })
        .collect::<Vec<_>>();
    let render = |parts: &[(&str, String)]| {
        parts
            .iter()
            .map(|(r, s)| format!("{r}: {s}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let raw = render(&parts);
    if i.path().ends_with("compare") {
        let ids = i.v["engineIds"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_else(|| {
                vec![
                    "lite",
                    "caveman",
                    "aggressive",
                    "ultra",
                    "rtk",
                    "session-dedup",
                    "headroom",
                    "ccr",
                ]
            });
        let mut rows = vec![];
        for engine in ids {
            let compressed = shrink(i, &raw, engine, true);
            let n = tokens(&compressed);
            let old = tokens(&raw).max(1);
            let words = raw.split_whitespace().collect::<BTreeSet<_>>();
            let kept = compressed.split_whitespace().collect::<BTreeSet<_>>();
            rows.push(json!({"engine":engine,"totalCompressedTokens":n,"meanRetention":words.intersection(&kept).count()as f64/words.len().max(1)as f64,"meanSavingsPercent":100.*old.saturating_sub(n)as f64/old as f64}))
        }
        return ok(json!({"rows":rows}));
    }
    let mode = i.v["mode"].as_str().unwrap_or("stacked");
    let pipeline = if let Some(id) = i.v["engineId"].as_str() {
        vec![id]
    } else if let Some(a) = i.v["pipeline"].as_array() {
        a.iter().filter_map(Value::as_str).collect()
    } else {
        match mode {
            "off" => vec![],
            "stacked" => vec!["rtk", "caveman"],
            _ => vec![mode],
        }
    };
    let mut stats = vec![];
    let mut warnings = vec![];
    let mut used = vec![];
    for id in pipeline {
        let mut a = 0;
        let mut b = 0;
        for (role, s) in &mut parts {
            if id == "rtk" && *role != "tool" {
                continue;
            }
            a += tokens(s);
            *s = shrink(i, s, id, *role == "tool");
            b += tokens(s)
        }
        if a == 0 {
            warnings.push(format!("{id}: skipped (no eligible content)"))
        }
        let actions = if a > b {
            used.push(id);
            vec![id]
        } else {
            vec![]
        };
        stats.push(json!({"engine":id,"originalTokens":a,"compressedTokens":b,"techniquesUsed":actions,"savingsPercent":100*a.saturating_sub(b)/a.max(1)}))
    }
    let comp = render(&parts);
    let a = tokens(&raw);
    let b = tokens(&comp);
    let saved = a.saturating_sub(b);
    let diff = if raw == comp {
        json!([{"type":"same","text":raw}])
    } else {
        json!([{"type":"removed","text":raw},{"type":"added","text":comp}])
    };
    ok(
        json!({"original":raw,"compressed":comp,"originalTokens":a,"compressedTokens":b,"tokensSaved":saved,"savingsPct":(100.*saved as f64/a.max(1)as f64).round(),"techniquesUsed":used,"engineBreakdown":stats,"riskGate":null,"quantumLock":null,"durationMs":0,"mode":mode,"intensity":i.v["intensity"],"outputMode":i.v["outputMode"],"skippedReasons":[],"diff":diff,"preservedBlocks":[],"ruleRemovals":[],"rulesApplied":[],"validation":{"valid":true,"errors":[],"warnings":warnings,"fallbackApplied":false},"validationWarnings":warnings,"validationErrors":[],"fallbackApplied":false,"fallbackReason":null,"fallbackReasons":[]}),
    )
}
