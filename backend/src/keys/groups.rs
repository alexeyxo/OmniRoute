// Groups can only narrow the permissions of an API key.
use super::*;
use axum::{
    body::Bytes,
    extract::Path,
    http::{HeaderMap, Uri},
};
use chrono::{SecondsFormat, Utc};
use uuid::Uuid;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/keys/groups", get(handle).post(handle))
        .route(
            "/api/keys/groups/{id}",
            get(handle).put(handle).delete(handle),
        )
        .route(
            "/api/keys/groups/{id}/keys",
            get(handle).post(handle).delete(handle),
        )
        .route(
            "/api/keys/groups/{id}/permissions",
            get(handle).post(handle).delete(handle),
        )
}
const GROUP: &str = "SELECT id,name,description,is_active,created_at,updated_at FROM key_groups";
fn group(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(native::rows(db, &format!("{GROUP} WHERE id=?"), [id])?.pop())
}
fn members(db: &Connection, id: &str) -> Result<Vec<Value>> {
    native::rows(
        db,
        "SELECT key_id,group_id,created_at FROM key_group_members WHERE group_id=? ORDER BY created_at",
        [id],
    )
}
fn permissions(db: &Connection, id: &str) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id,group_id AS groupId,model_pattern AS modelPattern,provider,
    access_type AS accessType,created_at AS createdAt FROM group_model_permissions
    WHERE group_id=? ORDER BY access_type,model_pattern",
    )?;
    Ok(stmt
        .query_map([id], |r| admin::row_value(r, true))?
        .collect::<rusqlite::Result<_>>()?)
}
fn fail(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({"error":msg}))).into_response()
}
fn created(v: Value) -> Response {
    (StatusCode::CREATED, Json(v)).into_response()
}
fn body(raw: &[u8], section: &str, update: bool) -> Result<Value, Box<Response>> {
    let Ok(v) = serde_json::from_slice::<Value>(raw) else {
        return Err(Box::new(validation::invalid(vec![])));
    };
    if let Err(message) = validation::field(&json!({"type":"object"}), Some(&v)) {
        return Err(Box::new(validation::invalid(vec![
            json!({"field":"","message":message}),
        ])));
    }
    let mut errors = vec![];
    let mut out = json!({});
    let fields: &[&str] = match section {
        "keys" => &["keyId"],
        "permissions" => &["modelPattern", "accessType", "provider"],
        _ if update => &["name", "description", "isActive"],
        _ => &["name", "description"],
    };
    for &k in fields {
        if v.get(k).is_none() && (update || matches!(k, "description" | "provider")) {
            continue;
        }
        let schema = match k {
            "isActive" => json!({"type":"boolean"}),
            "accessType" => json!({"enum":["allow","deny"]}),
            _ => json!({"type":"string"}),
        };
        let checked = validation::field(&schema, v.get(k)).and_then(|value| {
            if !matches!(k, "name" | "modelPattern" | "keyId" | "provider") {
                return Ok(value);
            }
            let s = value.as_str().unwrap().trim();
            if s.is_empty() {
                return Err(match k {
                    "provider" => "Too small: expected string to have >=1 characters".into(),
                    "name" if update => "name cannot be empty".into(),
                    _ => format!("{k} is required"),
                });
            }
            Ok(json!(s))
        });
        match checked {
            Ok(v) => out[k] = v,
            Err(message) => errors.push(json!({"field":k,"message":message})),
        }
    }
    if update && errors.is_empty() && out == json!({}) {
        errors.push(json!({"field":"","message":"At least one update field is required"}));
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(Box::new(validation::invalid(errors)))
    }
}
async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(path): Path<HashMap<String, String>>,
    Query(query): Query<HashMap<String, String>>,
    raw: Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let id = path.get("id").cloned();
    let section = match uri.path().split('/').nth(5) {
        Some("permissions") => "permissions",
        Some("keys") => "keys",
        _ => "group",
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let resp = execute(&tx, &method, section, id.as_deref(), &query, &raw)?;
            if resp.status().is_success() {
                tx.commit()?
            }
            Ok(resp)
        })
        .await
        .unwrap_or_else(internal)
}
fn execute(
    db: &Connection,
    method: &Method,
    section: &str,
    id: Option<&str>,
    q: &HashMap<String, String>,
    raw: &[u8],
) -> Result<Response> {
    let get = matches!(*method, Method::GET | Method::HEAD);
    let missing = || fail(StatusCode::NOT_FOUND, "Group not found");
    let success = || Json(json!({"success":true})).into_response();
    if get && id.is_none() {
        return Ok(
            Json(json!({"groups":native::rows(db,&format!("{GROUP} ORDER BY name"),[])?}))
                .into_response(),
        );
    }
    let existing = id.map(|id| group(db, id)).transpose()?.flatten();
    if id.is_some() && existing.is_none() && *method != Method::PUT && *method != Method::DELETE {
        return Ok(missing());
    }
    let id = id.unwrap_or_default();
    if get {
        let result = match section {
            "permissions" => json!({"permissions":permissions(db,id)?}),
            "keys" => json!({"members":members(db,id)?}),
            _ => {
                let Some(mut g) = existing else {
                    return Ok(missing());
                };
                let members = members(db, id)?;
                g["permissions"] = json!(permissions(db, id)?);
                g["memberCount"] = json!(members.len());
                json!({"group":g,"members":members})
            }
        };
        return Ok(Json(result).into_response());
    }
    if *method == Method::DELETE {
        let (param, sql, message) = match section {
            "permissions" => (
                "permissionId",
                "DELETE FROM group_model_permissions WHERE id=? AND group_id=?",
                "Permission not found",
            ),
            "keys" => (
                "keyId",
                "DELETE FROM key_group_members WHERE key_id=? AND group_id=?",
                "Key not found in group",
            ),
            _ => {
                return Ok(
                    if db.execute("DELETE FROM key_groups WHERE id=?", [id])? == 0 {
                        missing()
                    } else {
                        success()
                    },
                );
            }
        };
        let Some(value) = q.get(param).filter(|s| !s.is_empty()) else {
            return Ok(fail(
                StatusCode::BAD_REQUEST,
                &format!("{param} query param required"),
            ));
        };
        return Ok(if db.execute(sql, params![value, id])? == 0 {
            fail(StatusCode::NOT_FOUND, message)
        } else {
            success()
        });
    }
    let update = *method == Method::PUT;
    let input = match body(raw, section, update) {
        Ok(v) => v,
        Err(resp) => return Ok(*resp),
    };
    let text = |field: &str| input[field].as_str();
    let key = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    match section {
        "permissions" => {
            db.execute("INSERT INTO group_model_permissions(id,group_id,model_pattern,provider,access_type,created_at) VALUES(?,?,?,?,?,?)",
            params![key,id,text("modelPattern"),text("provider"),text("accessType"),now])?;
            let permission = permissions(db, id)?.into_iter().find(|p| p["id"] == key);
            Ok(created(json!({"permission":permission})))
        }
        "keys" => {
            let result = db.execute(
                "INSERT OR IGNORE INTO key_group_members(key_id,group_id) VALUES(?,?)",
                params![text("keyId"), id],
            );
            Ok(if result.is_err() {
                fail(StatusCode::INTERNAL_SERVER_ERROR, "Failed to add key")
            } else {
                created(json!({"success":true}))
            })
        }
        _ if update => {
            if existing.is_none() {
                return Ok(missing());
            }
            db.execute(
                "UPDATE key_groups SET name=coalesce(?,name),description=coalesce(?,description),
          is_active=coalesce(?,is_active),updated_at=datetime('now') WHERE id=?",
                params![
                    text("name"),
                    text("description"),
                    input["isActive"].as_bool(),
                    id
                ],
            )?;
            Ok(Json(json!({"group":group(db,id)?})).into_response())
        }
        _ => {
            db.execute("INSERT INTO key_groups(id,name,description,created_at,updated_at) VALUES(?1,?2,?3,?4,?4)",
         params![key,text("name"),text("description").unwrap_or_default(),now])?;
            Ok(created(json!({"group":group(db,&key)?})))
        }
    }
}

struct Rule {
    pattern: String,
    provider: Option<String>,
    deny: bool,
}
pub(crate) struct Access {
    rules: Vec<Rule>,
    prefixes: HashMap<String, String>,
}
pub(super) fn access(db: &Connection, id: &str) -> Result<Option<Arc<Access>>> {
    // A left join distinguishes an empty group (deny all) from no membership.
    let mut query = db.prepare(
        "SELECT g.is_active,p.model_pattern,p.provider,p.access_type
   FROM key_group_members m JOIN key_groups g ON g.id=m.group_id
   LEFT JOIN group_model_permissions p ON p.group_id=g.id WHERE m.key_id=?",
    )?;
    let mut rows = query.query([id])?;
    let mut member = false;
    let mut rules = vec![];
    while let Some(r) = rows.next()? {
        member = true;
        if let Some(pattern) = r.get::<_, Option<String>>(1)? {
            let deny = r.get::<_, String>(3)? == "deny";
            if deny || r.get::<_, bool>(0)? {
                rules.push(Rule {
                    pattern,
                    provider: r.get::<_, Option<String>>(2)?.filter(|s| !s.is_empty()),
                    deny,
                });
            }
        }
    }
    if !member {
        return Ok(None);
    }
    let prefixes = db
        .prepare("SELECT id,prefix FROM provider_nodes WHERE length(prefix)>0")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(Arc::new(Access { rules, prefixes })))
}

// Only '*' is special. Keep punctuation literal, case-sensitive and avoid regex backtracking.
fn matches_pattern(pattern: &str, model: &str) -> bool {
    let Some((head, after)) = pattern.split_once('*') else {
        return pattern == model;
    };
    let Some(mut rest) = model.strip_prefix(head) else {
        return false;
    };
    let mut pieces = after.split('*');
    let tail = pieces.next_back().unwrap();
    let Some(middle) = rest.strip_suffix(tail) else {
        return false;
    };
    rest = middle;
    for piece in pieces {
        let Some((_, suffix)) = rest.split_once(piece) else {
            return false;
        };
        rest = suffix;
    }
    true
}
impl Access {
    fn accept(&self, model: &str, names: &[&str]) -> bool {
        let full = names
            .iter()
            .map(|name| format!("{name}/{model}"))
            .collect::<Vec<_>>();
        let mut granted = false;
        for rule in &self.rules {
            if names.is_empty() && rule.provider.is_some() {
                continue;
            }
            let matches = |v: &str| matches_pattern(&rule.pattern, v);
            let matched = if names.is_empty() {
                matches(model)
            } else {
                names.iter().zip(&full).any(|(name, id)| {
                    rule.provider.as_deref().is_none_or(|s| s == *name)
                        && (matches(model) || matches(id))
                })
            };
            if matched {
                if rule.deny {
                    return false;
                }
                granted = true;
            }
        }
        granted
    }
    pub(crate) fn allows(&self, model: &str) -> bool {
        if let Some((provider, short)) = model.split_once('/') {
            if let Some(prefix) = self.prefixes.get(provider) {
                return self.target(provider, prefix, short);
            }
            self.accept(short, &[provider])
        } else {
            self.accept(model, &[])
        }
    }
    pub(crate) fn target(&self, provider: &str, alias: &str, model: &str) -> bool {
        if provider == alias || alias.is_empty() {
            self.accept(model, &[provider])
        } else {
            self.accept(model, &[provider, alias])
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn patterns_are_case_sensitive_and_only_star_is_special() {
        for (pattern, id, expected) in [
            ("*", "a/b", true),
            ("gpt-4.1*", "gpt-4o1-preview", false),
            ("gpt-4(*", "gpt-4(x", true),
            ("*+*", "a+b", true),
            ("a?", "ab", false),
            ("A*", "a", false),
            ("abc*bc", "abc", false),
            ("a**b*c*", "abc", true),
        ] {
            assert_eq!(matches_pattern(pattern, id), expected);
        }
    }
}
