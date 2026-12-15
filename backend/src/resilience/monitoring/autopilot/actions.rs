use super::*;
use crate::resilience::model_locks::Locks;

const KINDS: [&str; 6] = [
    "clear_provider_breaker",
    "clear_connection_cooldown",
    "clear_stale_connection_error",
    "clear_model_lockout",
    "reactivate_connection",
    "deactivate_connection",
];

fn parse(raw: &[u8]) -> Result<Value, Box<Response>> {
    let Ok(body) = serde_json::from_slice::<Value>(raw) else {
        return Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid JSON body"}})),
            )
                .into_response(),
        ));
    };
    let mut errors = vec![];
    let mut check = |path: &str, schema: Value, v: Option<&Value>| {
        if let Err(message) = validation::field(&schema, v) {
            errors.push(json!({"field":path,"message":message}));
        }
    };
    if !body.is_object() {
        check("", json!({"type":"object"}), Some(&body));
    } else {
        check("type", json!({"enum":KINDS}), body.get("type"));
        let target = &body["target"];
        if !target.is_object() {
            check("target", json!({"type":"object"}), body.get("target"));
        } else {
            for name in ["provider", "connectionId", "model"] {
                if name == "provider" || target.get(name).is_some() {
                    check(
                        &format!("target.{name}"),
                        json!({"type":"string","minLength":1}),
                        target.get(name),
                    );
                }
            }
        }
        check(
            "preconditionsHash",
            json!({"type":"string","minLength":8,"maxLength":128}),
            body.get("preconditionsHash"),
        );
        for name in ["dryRun", "confirm"] {
            if body.get(name).is_some() {
                check(name, json!({"type":"boolean"}), body.get(name));
            }
        }
    }
    if !errors.is_empty() {
        let reason = json!({"message":"Invalid request","details":errors});
        return Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":reason}})),
            )
                .into_response(),
        ));
    }
    let mut out = body;
    out["target"]
        .as_object_mut()
        .unwrap()
        .retain(|k, _| matches!(k.as_str(), "provider" | "connectionId" | "model"));
    Ok(out)
}
fn reject(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({"success":false,"error":msg}))).into_response()
}

fn toggle(db: &Connection, id: &str, enabled: bool, at: &str) -> Result<()> {
    if flags::disabled_by_default(db, "CREDENTIAL_HEALTH_RETEST_AUTO_DISABLED")? {
        let stored = db.query_row(
            "SELECT provider_specific_data FROM provider_connections WHERE id=?",
            [id],
            |r| r.get::<_, Option<String>>(0),
        )?;
        let mut data: Value = serde_json::from_str(stored.as_deref().unwrap_or("{}"))?;
        if !data.is_object() {
            data = json!({});
        }
        let obj = data.as_object_mut().unwrap();
        obj.remove("autoDisabledAt");
        if enabled {
            obj.remove("operatorDisabledAt");
            obj.remove("banDisabledAt");
        } else {
            obj.insert("operatorDisabledAt".into(), json!(at));
        }
        db.execute(
            "UPDATE provider_connections SET provider_specific_data=? WHERE id=?",
            params![data.to_string(), id],
        )?;
    }
    db.execute(
        "UPDATE provider_connections SET is_active=?,updated_at=? WHERE id=?",
        params![enabled, at, id],
    )?;
    Ok(())
}

fn execute(db: &Connection, input: Value, locks: &mut Locks) -> Result<Response> {
    let target = &input["target"];
    let Some(provider_id) = text(&target["provider"]) else {
        return Ok(reject(StatusCode::BAD_REQUEST, "provider is required"));
    };
    let dry = input["dryRun"] == true;
    if !dry && input["confirm"] != true {
        return Ok(reject(StatusCode::BAD_REQUEST, "confirm must be true"));
    }
    // Recompute under the same write lock as the mutation. A dashboard click
    // cannot clear a new failure that occurred after the displayed observation.
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let now = Utc::now().timestamp_millis();
    let observations = locks.observations();
    let inputs = sources(&tx, &observations, None, now, true)?;
    let mut matching = None;
    'providers: for p in inputs.values() {
        for issue in issues(p, now, true) {
            for candidate in issue["actions"].as_array().into_iter().flatten() {
                if candidate["type"] == input["type"] && candidate["target"] == *target {
                    matching = Some(candidate.clone());
                    break 'providers;
                }
            }
        }
    }
    let Some(matched) = matching else {
        return Ok(reject(
            StatusCode::NOT_FOUND,
            "action is not currently applicable",
        ));
    };
    if matched["preconditionsHash"] != input["preconditionsHash"] {
        return Ok((StatusCode::CONFLICT,Json(json!({"success":false,"error":"autopilot observation changed; refresh before applying this action",
            "currentPreconditionsHash":matched["preconditionsHash"]}))).into_response());
    }
    let kind = input["type"].as_str().unwrap();
    let at = iso(now);
    let mut body =
        json!({"success":true,"dryRun":dry,"action":kind,"target":target,"checkedAt":at});
    if dry {
        return Ok(Json(body).into_response());
    }
    let id = target["connectionId"].as_str().unwrap_or_default();
    body["changed"] = match kind {
        "clear_provider_breaker" => {
            tx.execute(
                "DELETE FROM domain_circuit_breakers WHERE name=?",
                [provider_id],
            )?;
            json!({"circuitBreaker":"CLOSED"})
        }
        "clear_connection_cooldown" | "clear_stale_connection_error" => {
            tx.execute("UPDATE provider_connections SET test_status='active',error_code=NULL,last_error=NULL,last_error_at=NULL,
                last_error_type=NULL,last_error_source=NULL,backoff_level=0,rate_limited_until=NULL,updated_at=? WHERE id=?",
                params![at,id])?;
            json!({"testStatus":"active","errorCode":null,"lastError":null,"lastErrorAt":null,"lastErrorType":null,
                "lastErrorSource":null,"backoffLevel":0,"rateLimitedUntil":null})
        }
        "clear_model_lockout" => {
            let model = target["model"].as_str().unwrap_or_default();
            tx.commit()?;
            if !locks.clear_one(provider_id, id, model) {
                return Ok(reject(
                    StatusCode::CONFLICT,
                    "model lockout changed; refresh before retrying",
                ));
            }
            body["changed"] = json!({"removed":true});
            return Ok(Json(body).into_response());
        }
        "reactivate_connection" | "deactivate_connection" => {
            let enabled = kind == "reactivate_connection";
            toggle(&tx, id, enabled, &at)?;
            json!({"isActive":enabled})
        }
        _ => unreachable!(),
    };
    tx.commit()?;
    Ok(Json(body).into_response())
}

pub(crate) async fn apply(State(app): State<App>, headers: HeaderMap, raw: Bytes) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let input = match parse(&raw) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let mut locks = app
        .server
        .as_ref()
        .unwrap()
        .model_locks
        .clone()
        .lock_owned()
        .await;
    match app
        .store
        .run(move |db| execute(db, input, &mut locks))
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            eprintln!("Provider health action failed: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(
                    json!({"error":{"message":"Failed to apply provider health autopilot action"}}),
                ),
            )
                .into_response()
        }
    }
}
