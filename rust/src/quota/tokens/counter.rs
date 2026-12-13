use super::*;

fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn matching(db: &Connection, key: &str, provider: &str, model: &str) -> Result<Vec<Limit>> {
    Ok(db.prepare_cached("SELECT * FROM api_key_token_limits WHERE api_key_id=? AND enabled=1
        AND (scope_type='global' OR (scope_type='provider' AND scope_value=?) OR (scope_type='model' AND scope_value=?))")?
        .query_map(params![key,provider,model],Limit::row)?.collect::<rusqlite::Result<_>>()?)
}

impl Limit {
    fn counter(&self, db: &Connection, start: i64) -> Result<Option<i64>> {
        Ok(db.query_row("SELECT tokens_used FROM api_key_token_counters WHERE limit_id=? AND window_start=?",
            params![self.id,start.to_string()],|r|r.get(0)).optional()?)
    }
    fn history(&self, db: &Connection, start: i64, end: i64) -> Result<i64> {
        // Cache tokens are already included in input. Reasoning can be separate from output.
        let sum = match self.metric.as_deref() {
            Some("input") => "MAX(COALESCE(tokens_input,0),0)",
            Some("output") => "MAX(COALESCE(tokens_output,0),0)",
            _ => {
                "COALESCE(tokens_input,0)+COALESCE(tokens_output,0)+CASE WHEN COALESCE(tokens_reasoning,0)>COALESCE(tokens_output,0) THEN tokens_reasoning ELSE 0 END"
            }
        };
        let sql=format!("SELECT COALESCE(SUM({sum}),0) FROM usage_history WHERE api_key_id=? AND timestamp>=?
            AND (? IS NULL OR timestamp<?) AND (?='global' OR (?='model' AND model=?) OR (?='provider' AND provider=?))");
        let upper = self.metric.as_ref().map(|_| iso(end));
        Ok(db
            .query_row(
                &sql,
                params![
                    self.api_key_id,
                    iso(start),
                    upper,
                    upper,
                    self.scope_type,
                    self.scope_type,
                    self.scope_value,
                    self.scope_type,
                    self.scope_value
                ],
                |r| r.get::<_, i64>(0),
            )?
            .max(0))
    }
    pub(super) fn usage(&self, db: &Connection, start: i64, end: i64) -> Result<i64> {
        let stored = self.counter(db, start)?.unwrap_or(0);
        if self.metric.is_none() && stored > 0 {
            return Ok(stored);
        }
        // Directional counters only contain private requests omitted from usage_history.
        Ok(stored.saturating_add(self.history(db, start, end)?))
    }
    fn denial(&self, used: i64, now: i64, end: i64, resolved: bool) -> Response {
        let label = if self.scope_type == "global" {
            "account".to_owned()
        } else {
            format!("{} \"{}\"", self.scope_type, self.scope_value)
        };
        let prefix = format!(
            "Token limit exceeded for {label}: {used}/{}",
            self.token_limit
        );
        if resolved {
            return (StatusCode::TOO_MANY_REQUESTS,Json(json!({"error":{"type":"rate_limit_error","code":"TOKEN_LIMIT_EXCEEDED",
                "message":format!("{prefix} tokens used in the current window. Please try again later.")}}))).into_response();
        }
        let metric = self
            .metric
            .as_ref()
            .map(|m| format!("{m} "))
            .unwrap_or_default();
        let minutes = ((end - now + 59_999) / 60_000).max(1);
        let hours = if minutes >= 60 {
            format!("{}h ", minutes / 60)
        } else {
            String::new()
        };
        let seconds = ((end - now + 999) / 1000).max(1);
        let message = format!(
            "{prefix} {metric}tokens used in the current window. Resets in {hours}{}m.",
            minutes % 60
        );
        (StatusCode::TOO_MANY_REQUESTS,[("retry-after",seconds.to_string())],
            Json(json!({"error":{"type":"rate_limit_error","code":"token_limit_exceeded","message":message,"retry_after":seconds,"reset_at":iso(end)}}))).into_response()
    }
}

pub(crate) async fn check(
    app: &App,
    key: &str,
    provider: Option<&str>,
    model: &str,
) -> Option<Response> {
    let key = key.to_owned();
    let model = model.to_owned();
    let provider = provider.map(str::to_owned);
    let result = app
        .store
        .run(move |db| {
            let limits = matching(db, &key, provider.as_deref().unwrap_or(""), &model)?;
            let now = Utc::now();
            let mut breach: Option<(Limit, i64, i64)> = None;
            for limit in limits {
                let (start, end) = limit.window(now);
                let used = limit.usage(db, start, end)?;
                if used >= limit.token_limit
                    && breach
                        .as_ref()
                        .is_none_or(|(b, _, _)| b.token_limit > limit.token_limit)
                {
                    breach = Some((limit, used, end));
                }
            }
            Ok(breach.map(|(limit, used, end)| {
                limit.denial(used, now.timestamp_millis(), end, provider.is_some())
            }))
        })
        .await;
    result.unwrap_or_else(|e| {
        eprintln!("Token limit check failed: {e}");
        Some(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Token limit policy unavailable",
        ))
    })
}

// Called in the same transaction as usage_history, before inserting the current request.
// Seeding here counts each committed request once even when streams finish out of order.
pub(crate) fn record(
    db: &Connection,
    key: &str,
    provider: &str,
    model: &str,
    billable: u64,
    private: Option<(u64, u64)>,
) -> Result<()> {
    if billable == 0 {
        return Ok(());
    }
    let now = Utc::now();
    for limit in matching(db, key, provider, model)? {
        let delta = match (limit.metric.as_deref(), private) {
            (None, _) => billable,
            (Some("input"), Some((input, _))) => input,
            (Some("output"), Some((_, output))) => output,
            _ => continue,
        };
        if delta == 0 {
            continue;
        }
        let (start, end) = limit.window(now);
        let window = start.to_string();
        let mut seed = 0;
        if limit.metric.is_none() && limit.counter(db, start)?.is_none() {
            db.execute("INSERT INTO api_key_token_limit_reset_logs(limit_id,prev_tokens,window_start)
                    SELECT limit_id,tokens_used,? FROM (SELECT limit_id,tokens_used FROM api_key_token_counters
                    WHERE limit_id=? AND window_start<? ORDER BY window_start DESC LIMIT 1) WHERE tokens_used>0",
                    params![window,limit.id,window])?;
            seed = limit.history(db, start, end)?;
        }
        db.execute("INSERT INTO api_key_token_counters(limit_id,window_start,tokens_used) VALUES(?,?,?)
            ON CONFLICT(limit_id,window_start) DO UPDATE SET tokens_used=tokens_used+?,updated_at=datetime('now')",
            params![limit.id,window,seed.saturating_add(i64::try_from(delta)?),delta])?;
    }
    Ok(())
}

#[test]
fn rollover_and_history_are_applied_once() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE usage_history(api_key_id TEXT, model TEXT, provider TEXT, timestamp TEXT,
        tokens_input INTEGER, tokens_output INTEGER, tokens_reasoning INTEGER);",
    )?;
    db.execute_batch(include_str!("../../../schema/native024_token_limits.sql"))?;
    db.execute_batch("INSERT INTO api_key_token_limits(id,api_key_id,scope_type,token_limit)
        VALUES('l','k','global',100);
        INSERT INTO api_key_token_counters(limit_id,window_start,tokens_used) VALUES('l','1000000000000',37);
        INSERT INTO usage_history VALUES('k','m','p',strftime('%Y-%m-%dT%H:%M:%fZ','now'),11,2,3);")?;
    for _ in 0..2 {
        record(&db, "k", "p", "m", 9, None)?;
    }
    let limit = matching(&db, "k", "p", "m")?.pop().unwrap();
    let (start, end) = limit.window(Utc::now());
    assert_eq!(limit.usage(&db, start, end)?, 34);
    assert_eq!(
        db.query_row(
            "SELECT count(*),max(prev_tokens) FROM api_key_token_limit_reset_logs",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        )?,
        (1, 37)
    );
    Ok(())
}
