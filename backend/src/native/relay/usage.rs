use super::*;
use rusqlite::TransactionBehavior;

pub(super) struct Token {
    pub id: String,
    pub grant: String,
    pub prefix: String,
    pub models: Vec<String>,
    pub injection: bool,
    pub guard: bool,
    pub strict: bool,
}
pub(super) struct Usage {
    pub app: App,
    pub id: String,
    pub grant: String,
    pub request_id: Option<String>,
    pub ip: String,
    pub agent: String,
    pub start: Instant,
}
fn mode(db: &Connection, key: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT value FROM key_value WHERE namespace='feature_flags' AND key=?",
            [key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .or_else(|| var(key)))
}
pub(super) fn lookup(
    db: &Connection,
    hash: &str,
) -> Result<std::result::Result<Token, Box<Response>>> {
    let row = db.query_row(
        "SELECT id,token_prefix,allowed_models,expires_at FROM relay_tokens WHERE token_hash=? AND enabled=1",
        [hash],
        |r| Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<i64>>(3)?,
        )),
    ).optional()?;
    let Some((id, prefix, raw, expires)) = row else {
        return Ok(Err(Box::new(fault(401, "Invalid relay token"))));
    };
    if expires.is_some_and(|t| t != 0 && t < timestamp() as i64) {
        return Ok(Err(Box::new(fault(401, "Relay token expired"))));
    }
    let injection = mode(db, "INJECTION_GUARD_MODE")?
        .or_else(|| var("INPUT_SANITIZER_MODE"))
        .as_deref()
        == Some("block")
        && flags::enabled(db, "INPUT_SANITIZER_ENABLED", true)?;
    Ok(Ok(Token {
        id,
        prefix,
        models: serde_json::from_str(&raw)?,
        grant: raw,
        injection,
        guard: mode(db, "AGENT_GUARD_MODE")?
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("block")),
        strict: flags::disabled_by_default(db, "AGENT_GUARD_STRICT")?,
    }))
}

impl Usage {
    fn log(&self, db: &Connection, status: &str, code: u16) -> Result<()> {
        let now = timestamp();
        db.execute(
            "INSERT INTO relay_logs(token_id,request_id,status,status_code,latency_ms,client_ip,user_agent,created_at)
             SELECT id,?,?,?,?,?,?,? FROM relay_tokens WHERE id=?",
            params![self.request_id,status,code,self.start.elapsed().as_millis() as u64,self.ip,self.agent,now,self.id],
        )?;
        db.execute(
            "UPDATE relay_tokens SET last_used_at=? WHERE id=?",
            params![now, self.id],
        )?;
        Ok(())
    }

    // Check and reserve in a single write transaction. In-flight streams count
    // immediately, so parallel clients cannot all spend the last request.
    pub(super) async fn reserve(
        self,
        charge: bool,
    ) -> Result<std::result::Result<Self, Box<Response>>> {
        let app = self.app.clone();
        app.store.run(move |db| self.admit(db, charge)).await
    }

    fn admit(
        self,
        db: &Connection,
        charge: bool,
    ) -> Result<std::result::Result<Self, Box<Response>>> {
        let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        let now = timestamp();
        let minute = now - now % 60;
        let day = now - now % 86400;
        let quotas = tx
            .query_row(
                "SELECT max_requests_per_minute, max_requests_per_day FROM relay_tokens
             WHERE id=? AND allowed_models=? AND enabled=1 AND (expires_at IS NULL OR expires_at=0 OR expires_at>=?)",
                params![self.id, self.grant, now],
                |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
            )
            .optional()?;
        let Some((rpm, rpd)) = quotas else {
            return Ok(Err(Box::new(fault(401, "Invalid relay token"))));
        };
        let runtime = &self.app.server.as_ref().unwrap().relay;
        let ip_limited = runtime.limited(&self.id, &self.ip, minute);
        let (min_count,day_count) = tx.query_row(
            "SELECT coalesce(sum(CASE WHEN window_start=?1 THEN request_count ELSE 0 END),0),
             coalesce(sum(request_count),0) FROM relay_rate_limits WHERE token_id=?2 AND window_start>=?3",
            params![minute, self.id, day],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
        )?;
        let limited = ip_limited || min_count >= rpm || day_count >= rpd;
        if limited || charge {
            tx.execute(
                "INSERT INTO relay_rate_limits(token_id,window_start,request_count) VALUES(?,?,1)
                 ON CONFLICT(token_id,window_start) DO UPDATE SET request_count=request_count+1",
                params![self.id, minute],
            )?;
        }
        if limited {
            self.log(&tx, "rate_limited", 429)?;
            tx.commit()?;
            let period = if ip_limited || min_count >= rpm {
                60
            } else {
                86400
            };
            let mut r = if ip_limited {
                with(
                    fault(429, "Per-IP rate limit exceeded"),
                    "x-ratelimit-scope",
                    "ip",
                )
            } else {
                with(
                    fault(429, "Rate limit exceeded"),
                    "x-ratelimit-remaining",
                    "0",
                )
            };
            r.headers_mut()
                .insert(header::RETRY_AFTER, (period - now % period).into());
            return Ok(Err(Box::new(r)));
        }
        tx.commit()?;
        Ok(Ok(self))
    }
    pub(super) async fn finish(self, code: u16, failed: bool) {
        let app = self.app.clone();
        let result = app
            .store
            .run(move |db| {
                let tx = db.unchecked_transaction()?;
                self.log(&tx, if failed { "error" } else { "success" }, code)?;
                tx.commit()?;
                Ok(())
            })
            .await;
        if result.is_err() {
            eprintln!("Relay usage write failed");
        }
    }
}
