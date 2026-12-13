use super::*;
fn view(mut hook: Value) -> Value {
    hook["scope"] = if hook["scopeType"] == "combo" {
        json!({"type":"combo","comboId":hook["comboId"]})
    } else {
        json!({"type":"global"})
    };
    for k in ["scopeType", "comboId"] {
        hook.as_object_mut().unwrap().remove(k);
    }
    hook
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    let name = if i.m == Method::POST {
        i.text("name")
    } else if i.params.is_empty() {
        i.query("name")
    } else {
        i.param("name")
    };
    if i.m == Method::GET && name.is_empty() {
        let list = rows(
            db,
            "SELECT * FROM middleware_hooks ORDER BY priority,name",
            [],
        )?
        .into_iter()
        .map(view)
        .collect::<Vec<_>>();
        return ok(
            json!({"hooks":list,"registryStats":{"dbCount":list.len(),"registryCount":list.iter().filter(|x|x["enabled"]==true).count()}}),
        );
    }
    let mut old = rows(db, "SELECT * FROM middleware_hooks WHERE name=?", [name])?
        .pop()
        .map(view);
    if i.m == Method::POST {
        if old.is_some() {
            return fail(409, format!("Hook \"{name}\" already exists"));
        }
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        {
            return fail(400, "Invalid hook name");
        }
        old = Some(
            json!({"name":name,"description":"","priority":200,"scope":{"type":"global"},"createdAt":now(),"enabled":true,"runCount":0}),
        );
    }
    let Some(mut hook) = old else {
        return fail(404, "Hook not found");
    };
    if i.m == Method::GET {
        let mut out = json!({"hook":hook});
        if i.query("logs") == "true" {
            let limit = i.query("logLimit").parse::<u32>().unwrap_or(10).min(1000);
            out["logs"] = json!(rows(
                db,
                "SELECT * FROM middleware_logs WHERE hook_name=? ORDER BY timestamp DESC LIMIT ?",
                params![name, limit]
            )?);
        }
        return ok(out);
    }
    if i.m == Method::DELETE {
        db.execute("DELETE FROM middleware_hooks WHERE name=?", [name])?;
        return ok(json!({"success":true,"message":format!("Hook \"{name}\" deleted")}));
    }
    for k in ["description", "priority", "scope", "enabled", "code"] {
        if let Some(v) = i.v.get(k) {
            hook[k] = v.clone()
        }
    }
    let kind = hook["scope"]["type"].as_str().unwrap_or_default();
    let combo = hook["scope"]["comboId"]
        .as_str()
        .filter(|s| !s.trim().is_empty());
    let code = hook["code"].as_str().unwrap_or_default().trim();
    if code.is_empty()
        || !hook["priority"].is_i64()
        || !hook["enabled"].is_boolean()
        || !hook["description"].is_string()
        || !(kind == "global" || kind == "combo" && combo.is_some())
    {
        return fail(400, "Invalid request");
    }
    db.execute("INSERT INTO middleware_hooks (name,description,priority,scope_type,combo_id,enabled,code,created_at,updated_at)
 VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(name) DO UPDATE SET description=excluded.description,priority=excluded.priority,scope_type=excluded.scope_type,combo_id=excluded.combo_id,enabled=excluded.enabled,code=excluded.code,updated_at=excluded.updated_at",
 params![name,hook["description"].as_str(),hook["priority"].as_i64(),kind,combo,hook["enabled"].as_bool(),code,hook["createdAt"].as_str(),now()])?;
    let saved = rows(db, "SELECT * FROM middleware_hooks WHERE name=?", [name])?
        .pop()
        .unwrap();
    status(
        if i.m == Method::POST { 201 } else { 200 },
        json!({"hook":view(saved)}),
    )
}
