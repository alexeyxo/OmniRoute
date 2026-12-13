use super::auto::Pool;
use super::*;
use builder::CATALOG;

// Keep every candidate, including when a minimum of 1 would exceed 100%.
fn percentages(mut scores: Vec<f64>) -> Vec<f64> {
    let total: f64 = scores.iter().sum();
    if total <= 0. {
        return scores;
    }
    for w in &mut scores {
        *w = (*w / total * 100.).floor().max(1.);
    }
    let rounded: f64 = scores.iter().sum();
    if rounded > 100. {
        let (last, rest) = scores.split_last_mut().unwrap();
        let mut assigned = 0.;
        for w in rest {
            *w = *w / rounded * 100.;
            assigned += *w;
        }
        *last = 100. - assigned;
    } else {
        for w in scores.iter_mut().take(100 - rounded as usize) {
            *w += 1.;
        }
    }
    scores
}
pub(super) fn apply(db: &Connection, input: Option<Value>) -> Result<Response> {
    let Some(input) = input else {
        return Ok(reply(400, json!({"error":"Invalid JSON body"})));
    };
    let body = match validate::parse("duplicate", &input) {
        Ok(v) => v,
        Err(issues) => return Ok(reply(400, json!({"error":issues[0]["message"]}))),
    };
    let name = body["name"].as_str().unwrap_or_default();
    let spec = &CATALOG["auto"]["templates"][name];
    let Some(pack) = spec["pack"].as_str() else {
        return Ok(reply(
            422,
            json!({"error":format!("Unknown auto-combo template: \"{name}\"")}),
        ));
    };
    let weights = &CATALOG["auto"]["weights"][pack];
    let candidates = Pool::load(db)?;
    let mut pool = candidates.select(spec);
    auto::limit_chaos(&mut pool, spec);
    if pool.is_empty() {
        return Ok(reply(
            422,
            json!({"error":"No connected providers/models match this auto-combo template"}),
        ));
    }
    let scores = percentages(pool.iter().map(|c| c.score(weights, true)).collect());
    let models=pool.into_iter().zip(scores).enumerate().map(|(i,(c,w))|{
        let weight=if w.fract()==0.{json!(w as u32)}else{json!(w)};
        json!({"id":format!("auto-duplicate-{name}-{}",i+1),"kind":"model","model":c.model,"weight":weight})
    }).collect::<Vec<_>>();
    let names: HashSet<String> = db
        .prepare("SELECT name FROM combos")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let base = format!("static-{}", name.trim_start_matches("auto/"));
    let mut unique = base.clone();
    for i in 2.. {
        if !names.contains(&unique) {
            break;
        }
        unique = format!("{base} {i}");
    }
    let mut combo = json!({"name":unique,"models":models,"strategy":body["strategy"].as_str().unwrap_or("priority"),"description":format!("{name} @ {}",now()),"config":{"sourceAutoCombo":name,"weightPack":weights},"version":2});
    steps::normalize(&mut combo, &names);
    Ok(reply(201, insert(db, combo)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_snapshot_can_be_read_by_the_router() {
        let weights = percentages(vec![1.; 125]);
        assert_eq!(weights.iter().sum::<f64>(), 100.);
        let models = weights
            .into_iter()
            .enumerate()
            .map(|(i, w)| json!({"model":format!("local/model{i}"),"weight":w}))
            .collect::<Vec<_>>();
        let combo: Combo =
            serde_json::from_value(json!({"name":"test","strategy":"weighted","models":models}))
                .unwrap();
        assert_eq!(combo.models.len(), 125);
        assert!(
            combo
                .models
                .iter()
                .all(|entry| (entry.pair().1 - 0.8).abs() < 1e-9)
        );
    }
}
