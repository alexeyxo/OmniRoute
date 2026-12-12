// Same-stream post-tool measurements. Only numeric aggregates are kept, in a
// connection-local TEMP table that vanishes when the native server exits.
use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct Timing {
    last_chunk: Option<u64>,
    finished: Option<u64>,
    first_text: Option<u64>,
}
impl Timing {
    pub(super) fn observe(&mut self, event: &Value, ms: u64) {
        if self.first_text.is_some() {
            return;
        }
        let choice = &event["choices"][0];
        let delta = &choice["delta"];
        if delta["tool_calls"].is_array()
            || event["content_block"]["type"] == "tool_use"
            || event["delta"]["type"] == "input_json_delta"
        {
            self.last_chunk = Some(ms)
        }
        if choice["finish_reason"] == "tool_calls" || event["delta"]["stop_reason"] == "tool_use" {
            self.finished = Some(ms)
        }
        if (self.finished.is_some() || self.last_chunk.is_some())
            && (delta["content"].is_string()
                || delta["reasoning_content"].is_string()
                || delta["reasoning"].is_string()
                || event["delta"]["text"].is_string())
        {
            self.first_text = Some(ms);
        }
    }

    pub(super) fn record(&self, db: &Connection, provider: &str) -> rusqlite::Result<()> {
        let Some(end) = self.first_text else {
            return Ok(());
        };
        db.execute_batch("CREATE TEMP TABLE IF NOT EXISTS tool_latency(provider TEXT PRIMARY KEY,n INTEGER,ttft INTEGER,ttft_count INTEGER,gap INTEGER,gap_count INTEGER)")?;
        let ttft = self.finished.map(|v| end.saturating_sub(v));
        let gap = self.last_chunk.map(|v| end.saturating_sub(v));
        db.execute("INSERT INTO temp.tool_latency VALUES(?1,1,coalesce(?2,0),?2 IS NOT NULL,coalesce(?3,0),?3 IS NOT NULL)
                     ON CONFLICT(provider) DO UPDATE SET n=n+1,ttft=ttft+excluded.ttft,ttft_count=ttft_count+excluded.ttft_count,
                     gap=gap+excluded.gap,gap_count=gap_count+excluded.gap_count",params![provider,ttft,gap])?;
        Ok(())
    }
}
pub(crate) fn summary(db: &Connection) -> anyhow::Result<Value> {
    let mut result = json!({});
    if db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_temp_schema WHERE type='table' AND name='tool_latency')",[],|r|r.get::<_,bool>(0))?{
        let mut stmt=db.prepare("SELECT provider,n,coalesce(round(ttft*1.0/ttft_count),0),coalesce(round(gap*1.0/gap_count),0) FROM temp.tool_latency")?;
        let mut rows=stmt.query([])?;
        while let Some(row)=rows.next()?{
            let id=row.get::<_,String>(0)?;
            result[id]=json!({"measurementCount":row.get::<_,u64>(1)?,"avgTtftAfterToolMs":row.get::<_,f64>(2)? as u64,"avgGapAfterToolMs":row.get::<_,f64>(3)? as u64});
        }
    }
    Ok(result)
}
#[test]
fn records_first_text_once_and_resets_on_restart() -> anyhow::Result<()> {
    let db = Connection::open_in_memory()?;
    let mut first = Timing::default();
    first.observe(&json!({"choices":[{"delta":{"tool_calls":[{}]}}]}), 1);
    first.observe(&json!({"choices":[{"finish_reason":"tool_calls"}]}), 4);
    for time in [8, 26] {
        first.observe(&json!({"choices":[{"delta":{"content":"ok"}}]}), time);
    }
    first.record(&db, "p")?;
    let mut second = Timing::default();
    second.observe(&json!({"content_block":{"type":"tool_use"}}), 3);
    second.observe(&json!({"delta":{"text":"ok"}}), 11);
    second.record(&db, "p")?;
    assert_eq!(
        summary(&db)?,
        json!({"p":{"measurementCount":2,"avgTtftAfterToolMs":4,"avgGapAfterToolMs":8}})
    );
    assert_eq!(summary(&Connection::open_in_memory()?)?, json!({}));
    Ok(())
}
