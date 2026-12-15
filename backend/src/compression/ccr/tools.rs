use super::*;

fn reference(key: &Key, block: &Block) -> Value {
    json!({"hash":key.hash,"uri":format!("ccr://{}",key.hash),"marker":key.marker(block.chars)})
}

fn metadata(key: &Key, b: &Block, count: u64) -> Value {
    json!({"hash":key.hash,"bytes":b.content.len(),"chars":b.chars,"lines":b.lines,
        "contentType":b.content_type,"source":b.source,"createdAt":b.created,
        "lastAccessedAt":b.accessed,"expiresAt":b.expires,"retrievalCount":count})
}

impl Store {
    fn describe(&self, key: &Key, b: &Block) -> Value {
        json!({"reference":reference(key,b),"metadata":metadata(key,b,self.counts.get(key).copied().unwrap_or(0))})
    }
    fn list(&self, owner: &str, args: &Value) -> Value {
        let limit = args["limit"].as_u64().unwrap_or(25).clamp(1, 100) as usize;
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        let all = self.blocks.iter().rev().filter(|(k, _)| k.owner == owner);
        let total = self.blocks.keys().filter(|k| k.owner == owner).count();
        let entries: Vec<_> = all
            .skip(offset)
            .take(limit)
            .map(|(k, b)| self.describe(k, b))
            .collect();
        json!({"entries":entries,"total":total,"offset":offset,"limit":limit,"hasMore":offset.saturating_add(limit)<total})
    }
    fn stats(&self, owner: &str) -> Value {
        let empty = Lifecycle::default();
        let life = self.lifecycle.get(owner).unwrap_or(&empty);
        json!({"storage":"memory","entries":self.blocks.keys().filter(|k|k.owner==owner).count(),
            "bytes":self.usage.get(owner).copied().unwrap_or_default(),
            "limits":{"maxEntries":ENTRIES,"maxBlockBytes":MAX_BLOCK,"maxPrincipalBytes":OWNER_LIMIT,
                "maxGlobalBytes":TOTAL_LIMIT,"defaultTtlSeconds":DEFAULT_TTL,"maxTtlSeconds":MAX_TTL,"maxMcpFullBytes":FULL_LIMIT},
            "lifecycle":{"expiredEvictions":life.expired,"capacityEvictions":life.capacity,"rejectedStores":life.rejected}})
    }
    fn retrieve(&mut self, db: &Connection, key: &Key, args: &Value) -> (Value, Option<Arc<str>>) {
        let Some(b) = self.load(db, key, false) else {
            return (
                json!({"found":false,"error":"CCR block not found or expired"}),
                None,
            );
        };
        let count = self.counts.get(key).copied().unwrap_or_default();
        if b.content.len() > FULL_LIMIT && args["mode"].as_str().unwrap_or("full") == "full" {
            return (
                json!({"found":true,"tooLargeForFull":true,"metadata":metadata(key,&b,count),
                "suggestedModes":["head","tail","lines","grep","stats"]}),
                None,
            );
        }
        let mut updated = b;
        updated.accessed = timestamp();
        if let Some(hit) = self.blocks.to_back(key) {
            hit.accessed = updated.accessed;
        }
        let count = count.saturating_add(1);
        self.counts.insert(key.clone(), count);
        if self.counts.len() > ENTRIES {
            self.counts.pop_front();
        }
        (
            json!({"found":true,"metadata":metadata(key,&updated,count)}),
            Some(updated.content),
        )
    }
    fn tool(
        &mut self,
        db: &Connection,
        owner: &str,
        name: &str,
        args: &Value,
    ) -> Result<(Value, Option<Arc<str>>)> {
        let now = timestamp();
        let key = Key::new(owner, args["hash"].as_str().unwrap_or_default());
        let output = match name {
            "ccr_store" => {
                self.expire(now);
                let text = args["content"].as_str().unwrap_or_default();
                let key = Key::of(owner, text);
                let block = Block::new(
                    text,
                    "mcp",
                    args["contentType"].as_str().unwrap_or("text/plain").trim(),
                    args["ttlSeconds"].as_i64().unwrap_or(DEFAULT_TTL),
                    now,
                );
                if let Some(b) = self.save(db, &key, block) {
                    let mut out = self.describe(&key, &b);
                    out["stored"] = true.into();
                    out
                } else {
                    json!({"stored":false,"reason":"block_too_large"})
                }
            }
            "ccr_retrieve" => return Ok(self.retrieve(db, &key, args)),
            "ccr_inspect" => {
                if let Some(b) = self.load(db, &key, false) {
                    let mut out = self.describe(&key, &b);
                    out["found"] = true.into();
                    out
                } else {
                    json!({"found":false})
                }
            }
            "ccr_list" => {
                self.expire(now);
                self.list(owner, args)
            }
            "ccr_stats" => {
                self.expire(now);
                self.stats(owner)
            }
            "ccr_delete" => {
                let on_disk = durable()
                    && db.execute(
                        "DELETE FROM ccr_blocks WHERE principal_id=? AND hash=?",
                        params![owner, key.hash],
                    )? > 0;
                json!({"deleted":self.remove(&key)||on_disk})
            }
            _ => anyhow::bail!("unknown CCR tool"),
        };
        Ok((output, None))
    }
}

pub(crate) async fn invoke(app: &App, owner: &str, name: &str, args: Value) -> Result<Value> {
    let blocks = app
        .server
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("CCR unavailable"))?
        .ccr
        .clone();
    let (owner, name) = (owner.to_owned(), name.to_owned());
    let (mut out, content, args) = app
        .store
        .run(move |db| {
            let (out, content) = blocks
                .0
                .lock()
                .map_err(|_| anyhow::anyhow!("CCR store unavailable"))?
                .tool(db, &owner, &name, &args)?;
            Ok((out, content, args))
        })
        .await?;
    if let Some(text) = content {
        // No database connection or cache lock is held during the grep scan.
        match tokio::task::spawn_blocking(move || retrieve::query(&text, &args)).await? {
            Ok(result) => out["content"] = result.into(),
            Err(error) => out["error"] = error.into(),
        }
    }
    Ok(out)
}
