use super::*;
fn missing() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error":"Eval suite not found"})),
    )
        .into_response()
}
fn parse(raw: &Bytes) -> std::result::Result<Value, Box<Response>> {
    let Ok(body) = serde_json::from_slice::<Value>(raw) else {
        return Err(Box::new(validation::invalid(vec![
            json!({"field":"body","message":"Invalid JSON body"}),
        ])));
    };
    validation::normalize("evalSuite", body).map_err(|e| {
        Box::new(validation::invalid(vec![
            json!({"field":"body","message":e.to_string()}),
        ]))
    })
}
fn id(body: &Value) -> String {
    body["id"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}
pub(super) async fn create(State(app): State<App>, body: Bytes) -> Response {
    let data = match parse(&body) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    apply(app, id(&data), Method::POST, Some(data)).await
}
pub(super) async fn item(
    State(app): State<App>,
    Path(key): Path<String>,
    method: Method,
    body: Bytes,
) -> Response {
    let data = if method == Method::PUT {
        match parse(&body) {
            Ok(v) => Some(v),
            Err(r) => return *r,
        }
    } else {
        None
    };
    apply(app, key, method, data).await
}
async fn apply(app: App, key: String, method: Method, data: Option<Value>) -> Response {
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let exists = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM eval_suites WHERE id=?)",
                [&key],
                |r| r.get::<_, bool>(0),
            )?;
            if method != Method::POST && !exists {
                return Ok(missing());
            }
            if method == Method::DELETE {
                tx.execute("DELETE FROM eval_cases WHERE suite_id=?", [&key])?;
                tx.execute("DELETE FROM eval_suites WHERE id=?", [&key])?;
                tx.commit()?;
                return Ok(Json(json!({"success":true})).into_response());
            }
            if let Some(data) = data {
                save(&tx, &key, data)?;
            }
            let suite = read(&tx, &key)?;
            tx.commit()?;
            let code = if method == Method::POST {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            Ok((code, Json(json!({"suite":suite}))).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
fn save(db: &Connection, key: &str, data: Value) -> Result<()> {
    let now = stamp();
    db.execute("INSERT INTO eval_suites(id,name,description,created_at,updated_at) VALUES(?,?,?,?,?)
        ON CONFLICT(id) DO UPDATE SET name=excluded.name,description=excluded.description,updated_at=excluded.updated_at",
        params![key,data["name"].as_str(),data["description"].as_str().filter(|s|!s.is_empty()),now,now])?;
    db.execute("DELETE FROM eval_cases WHERE suite_id=?", [key])?;
    let mut stmt=db.prepare("INSERT INTO eval_cases(id,suite_id,sort_order,name,model,input_json,expected_strategy,expected_value,tags_json,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)")?;
    for (pos, case) in data["cases"].as_array().unwrap().iter().enumerate() {
        let tags = case
            .get("tags")
            .map_or_else(|| "[]".into(), Value::to_string);
        stmt.execute(params![
            id(case),
            key,
            pos,
            case["name"].as_str(),
            case["model"].as_str(),
            case["input"].to_string(),
            case["expected"]["strategy"].as_str(),
            case["expected"]["value"].as_str(),
            tags,
            now,
            now
        ])?;
    }
    Ok(())
}
pub(crate) fn read(db: &Connection, key: &str) -> Result<Value> {
    let mut suite=db.query_row("SELECT id,name,description,created_at AS createdAt,updated_at AS updatedAt FROM eval_suites WHERE id=?",[key],|r|admin::row_value(r,true))?;
    if suite["description"].is_null() {
        suite.as_object_mut().unwrap().remove("description");
    }
    let mut stmt=db.prepare("SELECT id,suite_id AS suiteId,sort_order AS sortOrder,name,model,created_at AS createdAt,updated_at AS updatedAt,input_json,expected_strategy,expected_value,tags_json FROM eval_cases WHERE suite_id=? ORDER BY sort_order,created_at")?;
    let mut cases = vec![];
    let mut rows = stmt.query([key])?;
    while let Some(row) = rows.next()? {
        let mut case = json!({"id":row.get::<_,String>(0)?,"suiteId":key,"sortOrder":row.get::<_,i64>(2)?,"name":row.get::<_,String>(3)?,
            "createdAt":row.get::<_,String>(5)?,"updatedAt":row.get::<_,String>(6)?,
            "input":serde_json::from_str::<Value>(&row.get::<_,String>(7)?)?,
            "expected":{"strategy":row.get::<_,String>(8)?,"value":row.get::<_,Option<String>>(9)?},
            "tags":serde_json::from_str::<Value>(&row.get::<_,Option<String>>(10)?.unwrap_or_else(||"[]".into()))?});
        if let Some(model) = row.get::<_, Option<String>>(4)? {
            case["model"] = json!(model);
        }
        cases.push(case);
    }
    suite["source"] = json!("custom");
    suite["caseCount"] = json!(cases.len());
    suite["cases"] = json!(cases);
    Ok(suite)
}
