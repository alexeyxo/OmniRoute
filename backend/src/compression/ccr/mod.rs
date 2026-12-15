// One process-local CCR store shared by chat, management and MCP. Only
// authenticated transport code supplies a principal, never a tool argument.
use super::*;
use hashlink::LinkedHashMap;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

mod chat;
mod tools;
pub(super) use chat::{annotate, apply};
pub(crate) use tools::invoke;

pub(crate) const ANON: &str = "__anon__";
const ENTRIES: usize = 5000;
const MAX_BLOCK: usize = 2 * 1024 * 1024;
const OWNER_LIMIT: usize = 16 * 1024 * 1024;
const TOTAL_LIMIT: usize = 64 * 1024 * 1024;
const DURABLE_LIMIT: usize = 512 * 1024;
const FULL_LIMIT: usize = 256 * 1024;
const DEFAULT_TTL: i64 = 86400;
const MAX_TTL: i64 = 7 * DEFAULT_TTL;

fn durable() -> bool {
    std::env::var("COMPRESSION_CCR_DURABLE_STORE").as_deref() != Ok("false")
}
fn timestamp() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Eq, PartialEq, Hash)]
struct Key {
    owner: String,
    hash: String,
}
impl Key {
    fn new(owner: &str, hash: &str) -> Self {
        Self {
            owner: owner.into(),
            hash: hash.into(),
        }
    }
    fn of(owner: &str, text: &str) -> Self {
        Self {
            owner: owner.into(),
            hash: hex::encode(&Sha256::digest(text)[..12]),
        }
    }
    fn marker(&self, chars: usize) -> String {
        format!("[CCR retrieve hash={} chars={chars}]", self.hash)
    }
}
#[derive(Clone)]
struct Block {
    content: Arc<str>,
    chars: usize,
    lines: usize,
    content_type: String,
    source: String,
    created: i64,
    accessed: i64,
    expires: i64,
}
impl Block {
    fn new(text: &str, source: &str, content_type: &str, ttl: i64, now: i64) -> Self {
        Self {
            content: text.into(),
            chars: text.encode_utf16().count(),
            lines: if text.is_empty() {
                0
            } else {
                1 + text.bytes().filter(|c| *c == b'\n').count()
            },
            source: source.into(),
            content_type: content_type.into(),
            created: now,
            accessed: now,
            expires: now + ttl * 1000,
        }
    }
    fn persist(&self, db: &Connection, key: &Key) -> rusqlite::Result<()> {
        db.execute("INSERT OR REPLACE INTO ccr_blocks(principal_id,hash,content,bytes,chars,lines,content_type,source,created_at,last_accessed_at,expires_at)
        VALUES(?,?,?,?,?,?,?,?,?,?,?)",params![key.owner,key.hash,&*self.content,self.content.len(),self.chars,self.lines,self.content_type,self.source,self.created,self.accessed,self.expires])?;
        Ok(())
    }
}
#[derive(Default)]
struct Lifecycle {
    expired: u64,
    capacity: u64,
    rejected: u64,
}
#[derive(Default)]
struct Store {
    blocks: LinkedHashMap<Key, Block>,
    counts: LinkedHashMap<Key, u64>,
    lifecycle: HashMap<String, Lifecycle>,
    usage: HashMap<String, usize>,
    bytes: usize,
    writes: usize,
}
#[derive(Default)]
pub(crate) struct Blocks(Mutex<Store>);

impl Store {
    fn counters(&mut self, owner: &str) -> &mut Lifecycle {
        self.lifecycle.entry(owner.into()).or_default()
    }
    fn remove(&mut self, key: &Key) -> bool {
        let Some(entry) = self.blocks.remove(key) else {
            return false;
        };
        self.bytes -= entry.content.len();
        if let Some(total) = self.usage.get_mut(&key.owner) {
            *total -= entry.content.len();
            if *total == 0 {
                self.usage.remove(&key.owner);
            }
        }
        true
    }
    fn expire(&mut self, now: i64) {
        let dead: Vec<_> = self
            .blocks
            .iter()
            .filter(|(_, b)| b.expires <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in dead {
            self.remove(&key);
            self.counters(&key.owner).expired += 1;
        }
    }
    fn admit(&mut self, key: Key, block: Block) {
        let size = block.content.len();
        if size > OWNER_LIMIT {
            return;
        }
        // Under global pressure evict this owner's oldest block first.
        // Capacity eviction leaves the durable row available for recovery.
        while self.blocks.len() >= ENTRIES
            || self.bytes + size > TOTAL_LIMIT
            || self.usage.get(&key.owner).copied().unwrap_or_default() + size > OWNER_LIMIT
        {
            let Some(old) = self
                .blocks
                .keys()
                .find(|k| k.owner == key.owner)
                .or_else(|| self.blocks.keys().next())
                .cloned()
            else {
                break;
            };
            self.remove(&old);
            self.counters(&old.owner).capacity += 1;
        }
        *self.usage.entry(key.owner.clone()).or_default() += size;
        self.bytes += size;
        self.blocks.insert(key, block);
    }
    fn save(&mut self, db: &Connection, key: &Key, mut block: Block) -> Option<Block> {
        if block.content.len() > MAX_BLOCK {
            self.counters(&key.owner).rejected += 1;
            return None;
        }
        if let Some(old) = self.blocks.to_back(key) {
            old.expires = block.expires;
            old.accessed = block.accessed;
            block = old.clone();
        } else {
            self.admit(key.clone(), block.clone());
        }
        if durable() && block.content.len() <= DURABLE_LIMIT {
            if block.persist(db, key).is_ok() {
                self.writes += 1;
                if self.writes.is_multiple_of(200) {
                    let _ = db.execute("DELETE FROM ccr_blocks WHERE expires_at<=?", [timestamp()]);
                }
            } else {
                eprintln!("CCR persistence unavailable, serving block from memory");
            }
        }
        Some(block)
    }
    fn load(&mut self, db: &Connection, key: &Key, touch: bool) -> Option<Block> {
        let now = timestamp();
        if self.blocks.get(key).is_some_and(|b| b.expires <= now) {
            self.remove(key);
            self.counters(&key.owner).expired += 1;
        }
        if self.blocks.contains_key(key) {
            if touch {
                self.blocks.to_back(key)?.accessed = now;
            }
            return self.blocks.get(key).cloned();
        }
        if !durable() {
            return None;
        }
        let block=db.query_row("SELECT content,chars,lines,content_type,source,created_at,expires_at FROM ccr_blocks WHERE principal_id=?1 AND hash=?2",
            params![key.owner,key.hash],|row|Ok(Block{content:row.get::<_,String>(0)?.into(),chars:row.get(1)?,lines:row.get(2)?,content_type:row.get(3)?,source:row.get(4)?,created:row.get(5)?,accessed:now,expires:row.get(6)?})).ok()?;
        if block.expires <= now {
            let _ = db.execute(
                "DELETE FROM ccr_blocks WHERE principal_id=? AND hash=? AND expires_at<=?",
                params![key.owner, key.hash, now],
            );
            return None;
        }
        let _ = db.execute(
            "UPDATE ccr_blocks SET last_accessed_at=? WHERE principal_id=? AND hash=?",
            params![now, key.owner, key.hash],
        );
        self.admit(key.clone(), block.clone());
        Some(block)
    }
}
impl Blocks {
    pub(super) fn management(&self, db: &Connection, hash: &str) -> Option<Arc<str>> {
        Some(
            self.0
                .lock()
                .ok()?
                .load(db, &Key::new(ANON, hash), true)?
                .content,
        )
    }
}
