use super::*;
use rusqlite::params_from_iter;

fn sql(v: &Value) -> Sql {
    match v {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(Sql::Integer)
            .unwrap_or_else(|| Sql::Real(n.as_f64().unwrap())),
        Value::String(s) => Sql::Text(s.clone()),
        _ => Sql::Text(v.to_string()),
    }
}
// All identifiers originate in the compiled field mapping or fixed literals.
fn insert(db: &Connection, table: &str, row: Vec<(&str, Sql)>) -> Result<()> {
    let columns = row.iter().map(|(c, _)| *c).collect::<Vec<_>>().join(",");
    let binds = vec!["?"; row.len()].join(",");
    db.execute(
        &format!("INSERT INTO {table}({columns}) VALUES({binds})"),
        params_from_iter(row.into_iter().map(|(_, v)| v)),
    )?;
    Ok(())
}
fn related(db: &Connection, key: &str, now: &str, source: &Value) -> Result<()> {
    for (name, spec) in SPEC["related"].as_object().unwrap() {
        let table = spec["table"].as_str().unwrap();
        let key_field = spec["keyColumn"].as_str().unwrap();
        let values = &source[if name == "groups" { "groupIds" } else { name }];
        if values.is_null() {
            continue;
        }
        let rows = values
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(values));
        for v in rows {
            let mut fields = vec![(key_field, Sql::Text(key.into()))];
            if matches!(
                name.as_str(),
                "tokenLimits" | "autoCandidateOverrides" | "reasoningRules"
            ) {
                fields.push(("id", Sql::Text(Uuid::new_v4().to_string())));
                fields.push(("created_at", Sql::Text(now.into())));
            }
            if name == "reasoningRules" {
                fields.push(("updated_at", Sql::Text(now.into())));
            }
            for field in spec["config"].as_array().unwrap() {
                let column = field.as_str().unwrap();
                let value = match column {
                    "group_id" => sql(v),
                    "metric" if v["metric"].is_null() => Sql::Text("total".into()),
                    "scope_value" if v["scopeType"] == "global" => Sql::Text(String::new()),
                    _ => sql(&v[backup::camel(column)]),
                };
                fields.push((column, value));
            }
            insert(db, table, fields)?;
        }
    }
    Ok(())
}

pub(super) fn issue(db: &Connection, app: &App, auth: bool, input: Value) -> Result<Value> {
    let mut data = validate_body("issue", &input)?;
    let policy = &mut data["policy"];
    permission(policy, auth)?;
    let scopes = policy["key"]["scopes"].as_array_mut().unwrap();
    scopes.push(json!("self:usage"));
    let mut seen = HashSet::new();
    scopes.retain(|s| seen.insert(s.clone()));
    let blocking = references::check(db, policy)?
        .into_iter()
        .filter(|i| i["blocking"] == true)
        .collect::<Vec<_>>();
    if !blocking.is_empty() {
        return Err(Failure(422,json!({"code":"REFERENCE_INVALID","error":"The policy references settings that no longer exist; edit them before creating the key","issues":blocking})).into());
    }
    let machine = &app.server.as_ref().unwrap().machine;
    let issued = secret::Issued::new(machine, app.shared.as_ref().unwrap())?;
    let id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let stamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let expires = json!(policy["expiry"]["ttlSeconds"].as_i64().map(|ttl| {
        (now + chrono::Duration::seconds(ttl)).to_rfc3339_opts(SecondsFormat::Millis, true)
    }));
    let mut row = vec![
        ("id", Sql::Text(id.clone())),
        ("machine_id", Sql::Text(machine.clone())),
        ("key", Sql::Text(issued.encrypted)),
        ("key_hash", Sql::Text(issued.hash)),
        ("key_prefix", Sql::Text(issued.prefix)),
        ("created_at", Sql::Text(stamp.clone())),
        ("expires_at", sql(&expires)),
    ];
    for spec in SPEC["fields"].as_array().unwrap() {
        row.push((
            spec["column"].as_str().unwrap(),
            sql(&policy["key"][spec["field"].as_str().unwrap()]),
        ));
    }
    let policy = policy.take();
    row.push(("name", sql(&data["name"])));
    insert(db, "api_keys", row)?;
    related(db, &id, &stamp, &policy["related"])?;
    let mut result = json!({"id":id,"key":issued.token,"machineId":machine,"name":data["name"],"policy":policy,"expiresAt":expires});
    let mut details =
        json!({"source":"policy","name":data["name"],"scopes":policy["key"]["scopes"]});
    if let Some(reference) = data.get("templateRef") {
        let current = db
            .query_row(
                "SELECT revision FROM key_templates WHERE id=?",
                [reference["id"].as_str()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        result["templateRef"] = reference.clone();
        result["templateRef"]["status"] = json!(match current {
            None => "missing",
            Some(n) if reference["revision"] == n => "current",
            _ => "stale",
        });
        details["source"] = json!("template");
        details["templateId"] = reference["id"].clone();
        details["templateRevision"] = reference["revision"].clone();
    }
    audit(db, "apiKey.create", &id, details)?;
    Ok(result)
}
