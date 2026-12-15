use super::*;
use routing::Target;

fn rate(prices: &Value, p: &config::Provider, model: &str) -> Option<f64> {
    prices[&p.alias][model]["input"]
        .as_f64()
        .or_else(|| prices[&p.id][model]["input"].as_f64())
}
pub(crate) async fn order(
    app: &App,
    s: &Snapshot,
    name: &str,
    targets: &mut [Target],
) -> Result<()> {
    if targets.len() < 2 {
        return Ok(());
    }
    let Some(c) = s.combos.iter().find(|c| c.name == name) else {
        return Ok(());
    };
    let mode = c.mode();
    match mode {
        "lkgp" => {
            let key = format!("{}:{}", name, if c.id.is_empty() { name } else { &c.id });
            if let Some(id) = app
                .store
                .run(move |db| Ok(dashboard::values(db, "lkgp")?.remove(&key)))
                .await?
            {
                targets.sort_by_key(|t| {
                    id != s.routes.providers[t.index].id && id != s.routes.providers[t.index].alias
                });
            }
        }
        "p2c" => {
            use rand::seq::SliceRandom;
            let health = app.store.run(resilience::health).await?;
            targets.shuffle(&mut rand::rng());
            let score = |t: &Target| {
                health[s.routes.providers[t.index]
                    .connection
                    .as_deref()
                    .unwrap_or_default()]["failures"]
                    .as_u64()
                    .unwrap_or_default()
            };
            if score(&targets[1]) < score(&targets[0]) {
                targets.swap(0, 1)
            }
        }
        "eco" | "cost" => {
            let prices = app.store.run(billing::prices).await?;
            let key = |t: &Target| {
                rate(&prices, &s.routes.providers[t.index], &t.model).unwrap_or(f64::INFINITY)
            };
            targets.sort_by(|a, b| key(a).total_cmp(&key(b)));
        }
        "latency" | "fast" | "rules" => {
            let recent=app.store.run(|db|rows(db,"SELECT provider,model,avg(latency_ms) latency,avg(success) reliability FROM (SELECT provider,model,latency_ms,success FROM usage_history ORDER BY id DESC LIMIT 1000) GROUP BY provider,model",[])).await?;
            let key = |t: &Target| {
                let provider = &s.routes.providers[t.index].id;
                let r = recent
                    .iter()
                    .find(|v| v["provider"] == *provider && v["model"] == t.model);
                match (mode, r) {
                    ("rules", Some(v)) => 1. - v["reliability"].as_f64().unwrap_or(1.),
                    ("rules", None) => 0.,
                    (_, Some(v)) => v["latency"].as_f64().unwrap_or(f64::INFINITY),
                    _ => f64::INFINITY,
                }
            };
            targets.sort_by(|a, b| key(a).total_cmp(&key(b)));
        }
        _ => (),
    }
    Ok(())
}
pub(super) async fn predict(app: &App, s: &Snapshot, tool: &str, a: &Value) -> Result<Value> {
    let prices = app.store.run(billing::prices).await?;
    if tool == "best_combo_for_task" {
        let task = a["taskType"].as_str().unwrap();
        let fitness = &CATALOG["TASK_FITNESS"][task];
        let preferred = fitness["preferred"].as_array().unwrap();
        let mut ranked = vec![];
        for c in s.combos.iter().filter(|c| c.is_active) {
            let Ok(targets) =
                s.routes
                    .resolve(&c.name, None, &s.combos, &mut routing::Counters::default())
            else {
                continue;
            };
            let mut score = 0;
            let mut free = true;
            for t in targets {
                let p = &s.routes.providers[t.index];
                if let Some(i) = preferred.iter().position(|v| v == &p.id || v == &p.alias) {
                    score += 10 * (preferred.len() - i)
                }
                free &= rate(&prices, p, &t.model) == Some(0.)
                    && prices[&p.alias][&t.model]["output"].as_f64() == Some(0.);
            }
            for word in fitness["traits"].as_array().unwrap() {
                if c.name.to_lowercase().contains(word.as_str().unwrap()) {
                    score += 5;
                }
            }
            ranked.push((score, free, c));
        }
        ranked.sort_by_key(|r| std::cmp::Reverse(r.0));
        let Some((score, _, best)) = ranked.first() else {
            anyhow::bail!("No enabled combos")
        };
        let alternatives=ranked.iter().skip(1).take(3).map(|(n,free,c)|json!({"id":c.id,"name":c.name,"tradeoff":if *free{"Zero token rate"}else if n<score{"Lower task match"}else{"Similar task match"}})).collect::<Vec<_>>();
        let free = ranked
            .iter()
            .skip(1)
            .find(|r| r.1)
            .map(|r| json!({"id":r.2.id,"name":r.2.name}));
        return Ok(
            json!({"recommendedCombo":{"id":best.id,"name":best.name,"reason":format!("Highest provider and trait score for {task}")},"alternatives":alternatives,"freeAlternative":free}),
        );
    }
    let model = match a["combo"].as_str() {
        Some(id) => &data::combo(s, id)?.name,
        None => s.mapped(a["model"].as_str().unwrap()),
    };
    let mut targets = s.routes.resolve(
        model,
        None,
        &s.combos,
        &mut app.counters.lock().await.clone(),
    )?;
    order(app, s, model, &mut targets).await?;
    let (health, quota) = app
        .store
        .run(|db| {
            Ok((
                resilience::health(db)?,
                resilience::quota(db, &Default::default())?,
            ))
        })
        .await?;
    let mut path = vec![];
    let mut worst = 0f64;
    for (i, t) in targets.iter().enumerate() {
        let p = &s.routes.providers[t.index];
        let cost = rate(&prices, p, &t.model)
            .map(|v| v * a["promptTokenEstimate"].as_f64().unwrap() / 1e6);
        worst = worst.max(cost.unwrap_or_default());
        let connection = p.connection.as_deref().unwrap_or_default();
        let remaining = quota["providers"]
            .as_array()
            .and_then(|v| v.iter().find(|r| r["connectionId"] == connection))
            .and_then(|r| r["percentRemaining"].as_f64());
        let chance = if targets.len() == 1 {
            1.
        } else if i == 0 {
            0.85
        } else {
            0.15 / (targets.len() - 1) as f64
        };
        path.push(json!({"provider":p.id,"model":t.model,"probability":chance,"estimatedCost":cost,"healthStatus":health[connection]["state"].as_str().unwrap_or("CLOSED"),"quotaAvailable":remaining}));
    }
    Ok(
        json!({"simulatedPath":path,"fallbackTree":{"primary":path[0]["provider"],"fallbacks":path.iter().skip(1).map(|v|&v["provider"]).collect::<Vec<_>>(),"worstCaseCost":worst}}),
    )
}
