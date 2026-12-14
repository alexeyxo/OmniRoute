use super::*;
use std::collections::{HashMap, HashSet};
use turns::hash;
use uuid::Uuid;

struct Entry {
    role: &'static str,
    digest: String,
}

struct Candidate {
    ids: HashSet<String>,
    parents: HashSet<String>,
    anchors: HashMap<String, Vec<String>>,
}
struct Match<'a> {
    length: usize,
    end: usize,
    node: &'a str,
    leaf: bool,
}

impl Candidate {
    fn load(db: &Connection, id: &str) -> Result<Self> {
        let mut index = Self {
            ids: HashSet::new(),
            parents: HashSet::new(),
            anchors: HashMap::new(),
        };
        let mut stmt=db.prepare("SELECT id,parent_id,content_hash FROM conversation_turn_nodes WHERE conversation_id=? ORDER BY rowid")?;
        let mut rows = stmt.query([id])?;
        while let Some(row) = rows.next()? {
            let node: String = row.get(0)?;
            index.ids.insert(node.clone());
            if let Some(parent) = row.get::<_, Option<String>>(1)? {
                index.parents.insert(parent);
            }
            index.anchors.entry(row.get(2)?).or_default().push(node);
        }
        Ok(index)
    }

    // Reconnect from any surviving slice of context. Prefer the longest
    // matching run, resolving ties at the tip to avoid forking a transcript.
    fn reconnect(&self, turns: &[Entry], budget: &mut usize) -> Option<Match<'_>> {
        let mut best: Option<Match<'_>> = None;
        for (start, turn) in turns.iter().enumerate() {
            let remaining = turns.len() - start;
            if *budget == 0
                || best
                    .as_ref()
                    .is_some_and(|b| remaining < b.length || (remaining == b.length && b.leaf))
            {
                break;
            }
            let Some(anchors) = self.anchors.get(&turn.digest) else {
                continue;
            };
            for anchor in anchors {
                if *budget == 0 {
                    break;
                }
                *budget -= 1;
                let mut parent = anchor;
                let mut end = start + 1;
                while end < turns.len() && *budget > 0 {
                    *budget -= 1;
                    let id = hash(&format!("{parent} {}", turns[end].digest));
                    let Some(node) = self.ids.get(&id) else { break };
                    parent = node;
                    end += 1;
                }
                let length = end - start;
                let leaf = !self.parents.contains(parent);
                if best
                    .as_ref()
                    .is_none_or(|b| length > b.length || (length == b.length && leaf && !b.leaf))
                {
                    best = Some(Match {
                        length,
                        end,
                        node: parent,
                        leaf,
                    });
                    if end == turns.len() {
                        return best;
                    }
                }
            }
        }
        best
    }
}

fn append(
    db: &Connection,
    id: &str,
    anchor: &str,
    turns: &[Entry],
    correlation: &str,
    now: &str,
) -> Result<()> {
    let mut parent = anchor.to_owned();
    let mut stmt=db.prepare("INSERT OR IGNORE INTO conversation_turn_nodes
        (id,conversation_id,parent_id,role,content_hash,last_correlation_id,first_seen_at,last_seen_at)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?7)")?;
    for turn in turns {
        let node = hash(&format!("{parent} {}", turn.digest));
        stmt.execute(params![
            node,
            id,
            (parent != id).then_some(&parent),
            turn.role,
            turn.digest,
            correlation,
            now
        ])?;
        parent = node;
    }
    Ok(())
}

fn candidates(db: &Connection, fingerprint: &str, turns: &[Entry]) -> Result<Vec<String>> {
    let n = turns.len();
    if n == 0 {
        return Ok(vec![]);
    }
    let probes = [
        turns[0].digest.as_str(),
        turns[(n - 1) / 2].digest.as_str(),
        turns[n.saturating_sub(3)].digest.as_str(),
    ];
    // A new prompt commonly matches no stored node at all. An indexed miss
    // rules out every candidate without probing the 500 most recent chains.
    // A hit still needs the original fingerprint, recency and overlap checks.
    if !db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM conversation_turn_nodes WHERE content_hash IN (?1,?2,?3))",
        )?
        .query_row(probes, |row| row.get::<_, bool>(0))?
    {
        return Ok(vec![]);
    }
    let mut stmt=db.prepare_cached("SELECT c.id, (SELECT count(DISTINCT content_hash) FROM conversation_turn_nodes n
        WHERE n.conversation_id=c.id AND content_hash IN (?1,?2,?3)) hits
        FROM (SELECT id,last_seen_at FROM agentic_conversations WHERE fingerprint_hash=?4
        ORDER BY last_seen_at DESC LIMIT 500) c WHERE hits>0 ORDER BY hits DESC,c.last_seen_at DESC LIMIT 20")?;
    Ok(stmt
        .query_map(params![probes[0], probes[1], probes[2], fingerprint], |r| {
            r.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) struct Plan {
    owner: Option<String>,
    external: Option<String>,
    fingerprints: Vec<String>,
    turns: Vec<Entry>,
}

fn trim_id(s: &str) -> Option<String> {
    let mut length = 0;
    let s: String = s
        .trim()
        .chars()
        .take_while(|c| {
            length += c.len_utf16();
            length <= 128
        })
        .collect();
    (!s.is_empty()).then_some(s)
}

pub(crate) struct Identity {
    external: Option<String>,
    client: Option<String>,
}
impl Identity {
    pub(crate) fn new(headers: &axum::http::HeaderMap) -> Self {
        let read = |k: &str| headers.get(k)?.to_str().ok().and_then(trim_id);
        let client = [
            "x-claude-code-session-id",
            "x-opencode-session",
            "session_id",
        ]
        .iter()
        .find_map(|k| read(k));
        Self {
            external: read("x-omniroute-session-id"),
            client,
        }
    }
}

impl Plan {
    pub(super) fn new(identity: Identity, owner: Option<&str>, model: &str, body: &Value) -> Self {
        let mut plan = Self {
            owner: owner.map(str::to_owned),
            external: identity.external,
            fingerprints: vec![],
            turns: vec![],
        };
        if plan.external.is_some() {
            return plan;
        }
        let key = owner.unwrap_or_default();
        let client = identity.client.or_else(|| {
            let raw = body["metadata"]["user_id"].as_str()?;
            if raw.encode_utf16().count() > 4096 {
                return None;
            }
            let meta: Value = serde_json::from_str(raw).ok()?;
            trim_id(meta["session_id"].as_str()?)
        });
        if let Some(session) = client {
            plan.fingerprints
                .push(hash(&format!("session|{key}|{session}")))
        }
        plan.fingerprints
            .push(hash(&format!("{key}|{model}|{}", turns::tool_names(body))));
        plan.turns = turns::extract(body)
            .into_iter()
            .map(|t| Entry {
                role: t.role,
                digest: t.digest(),
            })
            .collect();
        plan
    }

    pub(super) fn record(&self, db: &Connection, correlation: &str) -> Result<String> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        if let Some(id) = &self.external {
            db.execute("INSERT INTO agentic_conversations VALUES(?1,?2,'',0,'',1,?3,?3)
                ON CONFLICT(id) DO UPDATE SET turn_count=turn_count+1,last_seen_at=excluded.last_seen_at",params![id,self.owner,now])?;
            return Ok(id.clone());
        }
        let mut budget = 150_000;
        for fingerprint in &self.fingerprints {
            for id in candidates(db, fingerprint, &self.turns)? {
                if budget == 0 {
                    break;
                }
                let index = Candidate::load(db, &id)?;
                let Some(m) = index.reconnect(&self.turns, &mut budget) else {
                    continue;
                };
                if m.end < self.turns.len() && !m.leaf {
                    continue;
                }
                append(db, &id, m.node, &self.turns[m.end..], correlation, &now)?;
                db.execute("UPDATE agentic_conversations SET turn_count=turn_count+1,last_seen_at=? WHERE id=?",params![now,id])?;
                return Ok(id);
            }
        }
        let id = format!("conv_{}", Uuid::new_v4());
        db.execute(
            "INSERT INTO agentic_conversations VALUES(?1,?2,?3,0,'',1,?4,?4)",
            params![id, self.owner, self.fingerprints[0], now],
        )?;
        append(db, &id, &id, &self.turns, correlation, &now)?;
        Ok(id)
    }
}
