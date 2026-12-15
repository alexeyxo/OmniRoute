use super::*;
fn config(s: &Value) -> Value {
    json!({"enabled":s["enabled"],"strategy":s["defaultMode"],"autoTriggerMode":s["autoTriggerMode"],"maxTokens":s["autoTriggerTokens"],"targetRatio":0.7,"preserveSystemPrompt":s["preserveSystemPrompt"],"mcpDescriptionCompressionEnabled":s["mcpDescriptionCompressionEnabled"]!=false})
}
fn status(s: &Value, summary: &Value) -> Value {
    let mut settings = config(s);
    let enabled = settings["enabled"].take();
    let strategy = settings["strategy"].take();
    settings
        .as_object_mut()
        .unwrap()
        .retain(|_, v| !v.is_null());
    let n = summary["byMode"]
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .filter_map(|v| v["count"].as_u64())
        .sum::<u64>();
    let m = &summary["mcpDescriptionCompression"];
    json!({"enabled":enabled,"strategy":strategy,"settings":settings,"analytics":{"totalRequests":summary["totalRequests"],"compressedRequests":n,"tokensSaved":summary["totalTokensSaved"],"avgCompressionRatio":summary["avgSavingsPct"],"byMode":summary["byMode"],"byEngine":summary["byEngine"],"byCompressionCombo":summary["byCompressionCombo"],"validationFallbacks":summary["validationFallbacks"],"requestsWithReceipts":summary["realUsage"]["requestsWithReceipts"],"realUsage":summary["realUsage"],
    "mcpDescriptionCompression":{"descriptionsCompressed":0,"charsBefore":0,"charsAfter":0,"charsSaved":0,"estimatedTokensSaved":0,"persistedEstimatedTokensSaved":m["estimatedTokensSaved"],"persistedSnapshots":m["snapshots"],"source":"mcp_metadata_estimate","notProviderUsage":true}}})
}
fn engine(config: &Value, args: &Value) -> Value {
    let engine = args["engine"].as_str();
    let mut patch = json!({"enabled":engine!=Some("off")});
    if let Some(id) = engine {
        patch["defaultMode"] = json!(if id == "caveman" { "standard" } else { id });
        if !matches!(id, "off" | "stacked") {
            patch["engines"] = config["engines"].clone();
            for (k, v) in patch["engines"].as_object_mut().unwrap() {
                v["enabled"] = json!(k == id);
                if let Some(level) = args.get(format!("{k}Intensity")) {
                    v["level"] = level.clone()
                }
            }
        }
    }
    for (k, target, field) in [
        ("rtkIntensity", "rtkConfig", "intensity"),
        ("cavemanIntensity", "cavemanConfig", "intensity"),
        ("outputMode", "cavemanOutputMode", "enabled"),
    ] {
        if let Some(v) = args.get(k) {
            patch[target][field] = v.clone()
        }
    }
    patch
}
pub(super) async fn invoke(app: &App, tool: &str, args: Value) -> Result<Value> {
    let tool = tool.to_owned();
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            if tool == "list_compression_combos" {
                return Ok(json!({"combos":compression::combos(&tx,None)?}));
            }
            let mut s = compression::read_config(&tx, "defaults")?;
            if matches!(
                tool.as_str(),
                "compression_status" | "compression_combo_stats"
            ) {
                let days = match args["since"].as_str() {
                    Some("24h") => 1,
                    Some("7d") => 7,
                    Some("30d") => 30,
                    _ => 0,
                };
                let summary = compression::totals(&tx, days)?;
                if tool == "compression_status" {
                    let mut result=status(&s,&summary);
                    let (requests,hits,saved)=if tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='compression_cache_stats')",[],|r|r.get::<_,bool>(0))?{
                        tx.query_row("SELECT count(*),coalesce(sum(estimated_cache_hit),0),coalesce(avg(net_savings),0) FROM compression_cache_stats",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,f64>(2)?)))?
                    }else{(0,0,0.)};
                    result["cacheStats"]=json!({"hits":hits,"misses":requests.max(1)-hits,"hitRate":format!("{:.2}%",100.*hits as f64/requests.max(1) as f64),"tokensSaved":saved.round() as i64});
                    return Ok(result);
                }
                if let Some(id) = args["comboId"].as_str() {
                    let combo = summary["byCompressionCombo"]
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| json!({"count":0,"tokensSaved":0}));
                    return Ok(json!({"comboId":id,"summary":summary,"combo":combo}));
                }
                return Ok(summary);
            }
            let select = tool == "set_compression_engine";
            let mut patch = if select {
                engine(&s, &args)
            } else {
                let mut update = json!({});
                for k in [
                    "enabled",
                    "strategy",
                    "autoTriggerMode",
                    "maxTokens",
                    "preserveSystemPrompt",
                    "mcpDescriptionCompressionEnabled",
                ] {
                    if let Some(v) = args.get(k) {
                        update[match k {
                            "strategy" => "defaultMode",
                            "maxTokens" => "autoTriggerTokens",
                            _ => k,
                        }] = v.clone()
                    }
                }
                update
            };
            let original = patch.clone();
            compression::prepare_patch(&s, &mut patch);
            compression::merge(&mut s, &patch);
            native::put(&tx, "compression", "defaults", &s)?;
            let saved = compression::read_config(&tx, "defaults")?;
            tx.commit()?;
            Ok(if select {
                json!({"success":true,"settings":saved})
            } else {
                json!({"success":true,"updated":original,"settings":config(&saved)})
            })
        })
        .await
}
