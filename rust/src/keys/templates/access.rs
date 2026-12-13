use super::*;

fn conflict(status: u16, code: &str, msg: String) -> anyhow::Error {
    Failure(
        status,
        json!({"error":{"message":msg,"type":"invalid_request_error","code":code}}),
    )
    .into()
}
fn update(key: &Value, body: &Value, kind: &str) -> Result<Value> {
    let combos = kind == "combos";
    let current = &key[if combos {
        "allowedCombos"
    } else {
        "allowedModels"
    }];
    let all = if combos {
        current
            .as_array()
            .is_some_and(|a| a.contains(&json!("combo/*")))
    } else {
        key["modelAccessMode"] == "all"
    };
    let names = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    };
    let add = names(&body["add"][kind]);
    if all {
        if add.is_empty() {
            return Ok(current.clone());
        }
        if body["switchToRestricted"] != true {
            return Err(conflict(
                409,
                &format!("key_allows_all_{kind}"),
                format!(
                    "API key allows all {kind}. Specify switchToRestricted: true to switch to restricted access."
                ),
            ));
        }
    }
    let normalize = |name: &String| {
        if combos {
            combo_name(name).to_owned()
        } else {
            name.clone()
        }
    };
    let mut seen: HashSet<_> = names(&body["remove"][kind]).iter().map(normalize).collect();
    let mut next = if all { vec![] } else { names(current) };
    next.extend(add);
    next.retain(|s| seen.insert(normalize(s)));
    if all && next.is_empty() {
        return Err(conflict(
            400,
            "bad_request",
            format!("Switching to restricted {kind} cannot result in an empty allowlist"),
        ));
    }
    let max = if combos { 500 } else { 1000 };
    if next.len() > max {
        return Err(conflict(
            400,
            "bad_request",
            format!("Allowed {kind} list exceeds maximum limit of {max}"),
        ));
    }
    Ok(json!(next))
}

pub(super) async fn assign(
    State(app): State<App>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let Ok(value) = serde_json::from_slice(&bytes) else {
        return validation::invalid(vec![json!({"field":"body","message":"Invalid JSON body"})]);
    };
    let body = match validate::parse("access", &value) {
        Ok(v) => v,
        Err(errors) => {
            return validation::invalid(
                errors
                    .iter()
                    .map(|v| json!({"field":v["path"],"message":v["message"]}))
                    .collect(),
            );
        }
    };
    app.store
        .run(move |db| apply(db, &id, body))
        .await
        .unwrap_or_else(|err| match err.downcast::<Failure>() {
            Ok(Failure(status, body)) => {
                (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
            }
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":"Failed to assign key access"})),
            )
                .into_response(),
        })
}

fn apply(db: &Connection, id: &str, body: Value) -> Result<Response> {
    let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let Some(key) = tx
        .query_row("SELECT * FROM api_keys WHERE id=?", [id], row)
        .optional()?
    else {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({"error":"Key not found"})),
        )
            .into_response());
    };
    let models = update(&key, &body, "models")?;
    let combos = update(&key, &body, "combos")?;
    let mode = if key["modelAccessMode"] == "restricted" || models != json!([]) {
        "restricted"
    } else {
        "all"
    };
    let changed = key["allowedModels"] != models
        || key["allowedCombos"] != combos
        || key["modelAccessMode"] != mode;
    if changed {
        tx.execute(
            "UPDATE api_keys SET model_access_mode=?,allowed_models=?,allowed_combos=? WHERE id=?",
            params![mode, models.to_string(), combos.to_string(), id],
        )?;
    }
    tx.commit()?;
    Ok(Json(json!({"id":id,"modelAccessMode":mode,"allowedModels":models,"allowedCombos":combos,"changed":changed})).into_response())
}
