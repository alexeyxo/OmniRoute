use super::*;
fn balance(db: &Connection, id: &str) -> Result<f64> {
    Ok(db.query_row("SELECT COALESCE((SELECT SUM(amount) FROM token_ledger WHERE to_api_key_id=?1),0)-COALESCE((SELECT SUM(amount) FROM token_ledger WHERE from_api_key_id=?1),0)",[id],|r|r.get(0))?)
}
pub(super) fn history(db: &Connection, key: Option<&str>) -> Result<Response> {
    let Some(id) = key else {
        return Ok(invalid("apiKeyId required"));
    };
    let history = rows(
        db,
        "SELECT id,from_api_key_id AS fromApiKeyId,to_api_key_id AS toApiKeyId,amount,reason,idempotency_key AS idempotencyKey,created_at AS createdAt FROM token_ledger WHERE from_api_key_id=?1 OR to_api_key_id=?1 ORDER BY created_at DESC,id DESC LIMIT 20",
        [id],
    )?;
    Ok(ok(json!({"history":history,"balance":balance(db,id)?})))
}
pub(super) fn send(db: &Connection, v: &Value) -> Result<Response> {
    if let Some(err) =
        validate::invalid_fields(v, &["fromApiKeyId", "toApiKeyId", "amount", "reason"])
    {
        return Ok(err);
    }
    let from = v["fromApiKeyId"].as_str().unwrap();
    let to = v["toApiKeyId"].as_str().unwrap();
    if from == to {
        return Ok(invalid("Cannot transfer to yourself"));
    }
    let amount = v["amount"].as_f64().unwrap();
    let reason = v["reason"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("transfer");
    let key = uuid::Uuid::new_v4().to_string();
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    if balance(&tx, from)? < amount {
        return Ok(invalid("insufficient_balance"));
    }
    tx.execute("INSERT INTO token_ledger(from_api_key_id,to_api_key_id,amount,reason,idempotency_key) VALUES(?,?,?,?,?)",params![from,to,amount,reason,key])?;
    tx.commit()?;
    Ok(ok(json!({"success":true,"idempotencyKey":key})))
}
