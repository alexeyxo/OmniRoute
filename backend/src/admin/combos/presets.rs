use super::*;
pub(super) fn apply(db: &Connection, body: Value) -> Result<Response> {
    let Some(preset @ ("cursor" | "claude")) = body["preset"]
        .as_str()
        .filter(|_| body.as_object().unwrap().len() == 1)
    else {
        return Ok(reply(
            400,
            json!({"error":{"message":"Expected a Cursor or Claude preset","type":"invalid_request_error","code":"bad_request"}}),
        ));
    };
    let mut occupied = items(&SPEC["occupied"])
        .iter()
        .filter_map(|s| s.as_str().map(str::to_lowercase))
        .collect::<HashSet<_>>();
    let all = rows(db)?;
    occupied.extend(
        all.iter()
            .filter_map(|c| c["name"].as_str().map(str::to_lowercase)),
    );
    let mut aliases = dashboard::values(db, "modelAliases")?;
    if let Some(map) = dashboard::values(db, "settings")?
        .get("modelAliases")
        .and_then(Value::as_object)
    {
        aliases.extend(map.clone())
    }
    occupied.extend(aliases.keys().map(|s| s.to_lowercase()));
    let mut targets = vec![];
    if preset == "cursor" {
        let live = dashboard::values(db, "syncedAvailableModels")?;
        for provider in ["cursor", "cu"] {
            for (key, models) in &live {
                let Some((p, id)) = key.split_once(':') else {
                    continue;
                };
                if p!=provider||!db.query_row("SELECT EXISTS(SELECT 1 FROM provider_connections WHERE id=? AND provider=? AND is_active!=0)",params![id,p],|r|r.get::<_,bool>(0))?{continue}
                for m in items(models) {
                    if let Some(name) = m["id"].as_str().or_else(|| m.as_str()) {
                        let entry = json!([name, format!("cu/{name}")]);
                        if !targets.contains(&entry) {
                            targets.push(entry);
                        }
                    }
                }
            }
        }
    }
    if targets.is_empty() {
        targets = items(&SPEC[preset]).to_vec()
    }
    let mut result = json!({"created":[],"skipped":[],"failed":[]});
    for target in targets {
        let name = target[0].as_str().unwrap();
        if !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        {
            continue;
        }
        let Ok(mut combo) = validate::parse(
            "create",
            &json!({"name":name,"models":[{"kind":"model","model":target[1]}]}),
        ) else {
            continue;
        };
        let lower = name.to_lowercase();
        let status = if occupied.contains(&lower)
            || aliases.iter().any(|(k, v)| {
                v.is_string() && k.contains(['*', '?']) && dashboard::matches(k, name)
            }) {
            "skipped"
        } else {
            steps::normalize(&mut combo, &HashSet::new());
            if insert(db, combo).is_ok() {
                "created"
            } else {
                "failed"
            }
        };
        if status != "failed" {
            occupied.insert(lower);
        }
        result[status].as_array_mut().unwrap().push(json!(name));
    }
    Ok(reply(200, result))
}
