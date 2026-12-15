use super::*;
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    let delete = i.m == Method::DELETE;
    let Some(ids) = i.v["ids"].as_array().filter(|a| {
        !a.is_empty()
            && a.iter()
                .all(|id| id.as_str().is_some_and(|s| !s.trim().is_empty()))
    }) else {
        return fail(400, "ids must be a non-empty array of connection IDs");
    };
    if !delete && (ids.len() > 100 || !i.v["isActive"].is_boolean()) {
        return fail(400, "Invalid request");
    }
    let enabled = i.v["isActive"] == true;
    let mut changed = 0;
    let mut missing = vec![];
    let mut providers = BTreeSet::new();
    for id in ids {
        let id = id.as_str().unwrap().trim();
        let Some(provider) = db
            .query_row(
                "SELECT provider FROM provider_connections WHERE id=?",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        else {
            missing.push(id);
            continue;
        };
        if delete {
            providers.insert(provider);
            changed += db.execute("DELETE FROM provider_connections WHERE id=?", [id])?;
        } else {
            if enabled && provider == "common-chatgpt-web" {
                return fail(410, "Provider retired");
            }
            changed += db.execute(
                "UPDATE provider_connections SET is_active=?,updated_at=? WHERE id=?",
                params![enabled, now(), id],
            )?;
        }
    }
    if delete {
        for provider in providers {
            db.execute("WITH ordered AS MATERIALIZED (SELECT id,ROW_NUMBER() OVER(ORDER BY priority,updated_at DESC) n FROM provider_connections WHERE provider=?1) UPDATE provider_connections SET priority=(SELECT n FROM ordered WHERE ordered.id=provider_connections.id) WHERE provider=?1",[provider])?;
        }
        ok(json!({"message":format!("Deleted {changed} connection(s)"),"deleted":changed}))
    } else {
        ok(
            json!({"message":format!("{} {changed} connection(s)",if enabled{"Activated"}else{"Deactivated"}),"updated":changed,"notFound":missing}),
        )
    }
}
