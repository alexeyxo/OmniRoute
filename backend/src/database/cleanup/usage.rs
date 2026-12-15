use super::*;
use rusqlite::params;

// Commit the two dashboard projections, team pricing evidence and removal of
// the source rows together. A failed batch can be retried without double billing.
pub(super) fn archive(db: &Connection, now: i64, days: i64, hourly: bool) -> Result<usize> {
    let tx = db.unchecked_transaction()?;
    // Keep raw data for directional token budgets over the longest active
    // reset interval. Legacy usage without a price source stays recoverable.
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS expired_usage AS
        SELECT u.*,n.cost,coalesce(u.provider_cost_usd,u.calculated_cost_usd,n.cost) charged,
          coalesce(u.calculated_cost_usd,u.provider_cost_usd,n.cost) list_price
        FROM usage_history u LEFT JOIN native_cost n ON n.usage_id=u.id WHERE 0",
    )?;
    let count=tx.execute("INSERT INTO temp.expired_usage
        SELECT u.*,n.cost,coalesce(u.provider_cost_usd,u.calculated_cost_usd,n.cost),
          coalesce(u.calculated_cost_usd,u.provider_cost_usd,n.cost)
        FROM usage_history u LEFT JOIN native_cost n ON n.usage_id=u.id
        WHERE timestamp<date(?1,'unixepoch') AND date(timestamp)<date(?1,'unixepoch')
        AND (n.usage_id IS NOT NULL OR provider_cost_usd IS NOT NULL OR calculated_cost_usd IS NOT NULL)
        AND (unixepoch(timestamp)<?2 OR (
            u.billing_team_id IS NULL AND NOT EXISTS (
            SELECT 1 FROM api_key_token_limits l WHERE l.api_key_id=u.api_key_id AND enabled=1)
            AND NOT EXISTS (SELECT 1 FROM domain_budgets b WHERE b.api_key_id=u.api_key_id)))
        ORDER BY timestamp LIMIT ?3",params![now-days*DAY,now-32*DAY,BATCH])?;
    if count > 0 {
        tx.execute(
            include_str!("rollup.sql"),
            [if hourly {
                "%Y-%m-%dT%H:00:00.000Z"
            } else {
                "%Y-%m-%dT00:00:00.000Z"
            }],
        )?;
        tx.execute_batch(include_str!("team.sql"))?;
        daily(&tx)?;
        let deleted = tx.execute(
            "DELETE FROM usage_history WHERE id IN (SELECT id FROM temp.expired_usage)",
            [],
        )?;
        anyhow::ensure!(deleted == count, "Incomplete usage archive");
        tx.execute("DELETE FROM temp.expired_usage", [])?;
    }
    tx.commit()?;
    Ok(count)
}

fn daily(db: &Connection) -> Result<()> {
    // Some imported daily tables have no unique constraint. Accumulate into
    // one matching row without coalescing unrelated imported rows.
    let mut groups = db.prepare_cached(
        "SELECT date(timestamp),coalesce(provider,'__unknown_provider__'),
        coalesce(model,'__unknown_model__'),count(*),coalesce(sum(tokens_input),0),coalesce(sum(tokens_output),0),
        total(charged),coalesce(sum(tokens_cache_read),0),sum(tokens_cache_read IS NULL),sum(charged IS NULL)
        FROM temp.expired_usage GROUP BY 1,2,3",
    )?;
    let mut rows = groups.query([])?;
    let mut insert=db.prepare_cached("INSERT INTO daily_usage_summary(date,provider,model,total_requests,total_input_tokens,total_output_tokens,total_cost,
        total_cache_read_tokens,cached_input_unknown_requests,unknown_evidence_requests,estimated_requests)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0)")?;
    let mut update=db.prepare_cached("UPDATE daily_usage_summary SET total_requests=total_requests+?4,total_input_tokens=total_input_tokens+?5,
        total_output_tokens=total_output_tokens+?6,total_cost=total_cost+?7,total_cache_read_tokens=coalesce(total_cache_read_tokens,0)+?8,
        cached_input_unknown_requests=coalesce(cached_input_unknown_requests,0)+?9,unknown_evidence_requests=coalesce(unknown_evidence_requests,0)+?10
        WHERE rowid=(SELECT rowid FROM daily_usage_summary WHERE date=?1 AND provider=?2 AND model=?3 ORDER BY rowid LIMIT 1)")?;
    while let Some(row) = rows.next()? {
        let values = (0..10)
            .map(|i| row.get::<_, rusqlite::types::Value>(i))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if update.execute(rusqlite::params_from_iter(&values))? == 0 {
            insert.execute(rusqlite::params_from_iter(&values))?;
        }
    }
    Ok(())
}
