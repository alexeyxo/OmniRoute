use super::*;
use protocol::{NewKey, StoredKey};
fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
pub(super) fn excluded(db: &Connection) -> Result<Vec<Value>> {
    let mut stmt = db.prepare("SELECT id,transports FROM passkeys LIMIT 20")?;
    Ok(stmt
        .query_map([], |r| {
            let transports: Vec<String> =
                serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or_default();
            let mut item = json!({"type":"public-key","id":r.get::<_,String>(0)?});
            if !transports.is_empty() {
                item["transports"] = json!(transports);
            }
            Ok(item)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(super) fn register(
    db: &Connection,
    key: NewKey,
    host: String,
    claims: Value,
    settings: Settings,
) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    if !sessions::active(&tx, &claims)?
        || dashboard::values(&tx, "settings")?.get("password") != settings.get("password")
    {
        return Ok(problem(401, SIGN_IN));
    }
    if tx.query_row("SELECT count(*) FROM passkeys", [], |r| {
        r.get::<_, usize>(0)
    })? >= 20
    {
        return Ok(problem(409, LIMIT));
    }
    let inserted=tx.execute("INSERT INTO passkeys(id,name,public_key,counter,transports,rp_id,device_type,backed_up,created_at)
        VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO NOTHING",
        params![key.id,key.name,key.public_key,key.counter,key.transports,host,if key.multi{"multiDevice"}else{"singleDevice"},key.backed_up,now()])?;
    if inserted == 0 {
        return Ok(problem(409, "This passkey is already registered."));
    }
    audit(
        &tx,
        "auth.passkey.register.success",
        true,
        None,
        json!({"passkeyId":key.id,"rpId":host}),
    )?;
    let passkey = passkeys::read(&tx, Some(&key.id))?.pop();
    tx.commit()?;
    Ok(reply(json!({"passkey":passkey})))
}
pub(super) fn find(db: &Connection, (id, host): (String, String)) -> Result<Option<StoredKey>> {
    Ok(db
        .query_row(
            "SELECT public_key,counter,device_type,backed_up FROM passkeys WHERE id=? AND rp_id=?",
            [id, host],
            |r| {
                Ok(StoredKey {
                    public_key: r.get(0)?,
                    counter: r.get(1)?,
                    multi: r.get::<_, String>(2)? == "multiDevice",
                    backed_up: r.get(3)?,
                })
            },
        )
        .optional()?)
}
// A concurrent login, deletion, or mode change must invalidate stale verification.
pub(super) fn advance(
    db: &Connection,
    id: &str,
    host: &str,
    stored: StoredKey,
    counter: u32,
) -> Result<bool> {
    if passkeys::modes(db, &dashboard::values(db, "settings")?)?.1 == "off" {
        return Ok(false);
    }
    Ok(db.execute("UPDATE passkeys SET counter=?,last_used_at=? WHERE id=? AND rp_id=? AND public_key=? AND counter=?",
        params![counter,now(),id,host,stored.public_key,stored.counter])?==1)
}
