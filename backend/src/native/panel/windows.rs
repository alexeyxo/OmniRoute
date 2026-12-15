use super::*;
pub(super) fn quota(db: &Connection, i: &Input) -> Result<Response> {
    let time = chrono::Utc::now().timestamp_millis();
    if i.m == Method::POST {
        match i.text("action") {
            "reset_expired" => {
                let n = db.execute(
                    "DELETE FROM provider_quota_state WHERE window_reset>0 AND window_reset<=?",
                    [time],
                )?;
                return ok(
                    json!({"success":true,"resetCount":n,"message":format!("Reset {n} expired quota windows.")}),
                );
            }
            "clear_connection"
                if !i.text("model").is_empty() && !i.text("connectionId").is_empty() =>
            {
                let id = i.text("connectionId");
                let model = i.text("model");
                db.execute(
                    "DELETE FROM provider_quota_state WHERE connection_id=? AND model=?",
                    params![id, model],
                )?;
                return ok(
                    json!({"success":true,"message":format!("Cleared quota state for connection {id} ({model}).")}),
                );
            }
            _ => return fail(400, "Invalid quota action"),
        }
    }
    let mut timers = vec![];
    let mut exhausted = 0usize;
    let mut used = 0;
    let mut max = 0;
    let mut sum = 0.;
    let connections = rows(
        db,
        "SELECT connection_id,model,tokens_used,token_limit,window_reset FROM provider_quota_state",
        [],
    )?
    .into_iter()
    .map(|mut v| {
        let reset = v["windowReset"].as_i64().unwrap_or_default();
        if reset > 0 {
            let mut timer = v.clone();
            timer["timeRemainingMs"] = (reset - time).max(0).into();
            timers.push(timer);
            if reset < time {
                v["tokensUsed"] = 0.into();
                v["tokenLimit"] = 0.into()
            }
        }
        let n = v["tokensUsed"].as_i64().unwrap_or_default();
        let limit = v["tokenLimit"].as_i64().unwrap_or_default();
        let remaining = (limit - n).max(0);
        let ratio = if limit > 0 {
            remaining as f64 / limit as f64
        } else {
            1.
        };
        used += n;
        max += limit;
        sum += ratio;
        let depleted = limit > 0 && ratio <= 0.05;
        exhausted += usize::from(depleted);
        v["isExhausted"] = depleted.into();
        v["tokensRemaining"] = remaining.into();
        v["remainingRatio"] = ratio.into();
        v
    })
    .collect::<Vec<_>>();
    let count = connections.len();
    ok(
        json!({"success":true,"timestamp":now(),"resetTimers":timers,"analytics":{"totalConnectionsTracked":count,"exhaustedConnections":exhausted,"healthyConnections":count-exhausted,"totalTokensUsed":used,"totalTokenLimit":max,"averageRemainingRatio":if count==0{1.}else{sum/count as f64},"connections":connections}}),
    )
}
