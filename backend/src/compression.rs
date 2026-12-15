use super::*;
use axum::{
    body::Bytes,
    extract::Path,
    http::{Method, Uri},
};
use rusqlite::{Connection, params};
use std::{collections::HashSet, sync::LazyLock};
use uuid::Uuid;

static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../schema/compression.json")).expect("compression catalog")
});
mod analytics;
pub(crate) use analytics::totals;
pub(crate) mod ccr;
pub(crate) mod memo;
mod retrieve;
pub(crate) mod rtk;
pub(crate) use rtk::apply as apply_chat;
pub fn routes() -> Router<App> {
    let mut router = Router::new()
        .route(
            "/api/compression/retrieve",
            axum::routing::post(retrieve::post),
        )
        .route("/api/monitoring/compression", get(memo::stats))
        .route("/api/analytics/compression", get(analytics::summary))
        .route("/api/context/analytics", get(analytics::summary))
        .route("/api/context/analytics/engine", get(analytics::engine))
        .route("/api/context/combos", get(collection).post(collection))
        .route(
            "/api/context/combos/default",
            get(default_plan).post(deprecated).put(deprecated),
        )
        .route("/api/context/combos/{id}", get(item).put(item).delete(item))
        .route(
            "/api/context/combos/{id}/assignments",
            get(assignments).put(assignments),
        )
        .route("/api/settings/compression/run-telemetry", get(telemetry))
        .route(
            "/api/settings/compression/mcp-accessibility",
            get(settings).put(settings),
        )
        .route("/api/settings/compression", get(settings).put(settings))
        .route("/api/context/rtk/test", axum::routing::post(rtk::preview))
        .route("/api/context/rtk/discover", get(rtk::discover))
        .route("/api/context/rtk/learn", get(rtk::learn))
        .route("/api/context/rtk/raw-output/{id}", get(rtk::raw))
        .route("/api/context/rtk/filters", get(rtk::filters))
        .route("/api/context/rtk/import", axum::routing::post(rtk::import))
        .route("/api/context/rtk/config", get(settings).put(settings))
        .route("/api/context/caveman/config", get(settings).put(settings));
    for (path, key) in [
        ("/api/compression/engines", "engines"),
        ("/api/compression/rules", "rules"),
        ("/api/settings/compression/rules", "rules"),
        ("/api/compression/language-packs", "languages"),
    ] {
        router = router.route(path, get(move || async move { Json(&CATALOG[key]) }));
    }
    router
}
fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn fail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}
fn missing() -> Response {
    fail(StatusCode::NOT_FOUND, "Compression combo not found")
}
fn input(kind: &str, bytes: &[u8]) -> std::result::Result<Value, Response> {
    let v = serde_json::from_slice(bytes)
        .map_err(|_| fail(StatusCode::BAD_REQUEST, "Invalid JSON body"))?;
    validation::parse(v, &CATALOG["schemas"][kind])
        .map_err(|e| validation::invalid(vec![json!({"field":"body","message":e.to_string()})]))
}
pub(crate) fn combos(db: &Connection, id: Option<&str>) -> Result<Vec<Value>> {
    let mut items = native::rows(
        db,
        "SELECT * FROM compression_combos WHERE ?1 IS NULL OR id=?1 ORDER BY is_default DESC,name COLLATE NOCASE",
        [id],
    )?;
    for v in &mut items {
        for key in ["pipeline", "languagePacks", "outputStyles"] {
            v[key] = serde_json::from_str(v[key].as_str().unwrap_or("[]"))?;
        }
        for key in ["outputMode", "isDefault"] {
            v[key] = (v[key] == 1 || v[key] == true).into();
        }
    }
    Ok(items)
}
fn persist(db: &Connection, mut combo: Value, changes: Value, create: bool) -> Result<Response> {
    if create {
        combo["id"] = Uuid::new_v4().to_string().into();
        combo["description"] = "".into();
        combo["isDefault"] = false.into();
        combo["createdAt"] = now().into();
    }
    for (key, value) in changes.as_object().unwrap() {
        if key == "languagePacks" && value.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        combo[key] = value.clone();
    }
    let mut seen = HashSet::new();
    combo["languagePacks"]
        .as_array_mut()
        .unwrap()
        .retain(|v| seen.insert(v.clone()));
    let id = combo["id"].as_str().unwrap();
    if create
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM compression_combos WHERE id=?)",
            [id],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(fail(
            StatusCode::CONFLICT,
            "Compression combo already exists",
        ));
    }
    if combo["isDefault"] == true {
        db.execute(
            "UPDATE compression_combos SET is_default=0 WHERE is_default=1",
            [],
        )?;
    }
    db.execute("INSERT INTO compression_combos(id,name,description,pipeline,language_packs,output_mode,output_mode_intensity,output_styles,is_default,created_at,updated_at)
        VALUES(?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,description=excluded.description,
        pipeline=excluded.pipeline,language_packs=excluded.language_packs,output_mode=excluded.output_mode,
        output_mode_intensity=excluded.output_mode_intensity,output_styles=excluded.output_styles,
        is_default=excluded.is_default,updated_at=excluded.updated_at",
        params![id,combo["name"].as_str(),combo["description"].as_str(),combo["pipeline"].to_string(),combo["languagePacks"].to_string(),
        combo["outputMode"].as_bool(),combo["outputModeIntensity"].as_str(),combo["outputStyles"].to_string(),
        combo["isDefault"].as_bool(),combo["createdAt"].as_str(),now()])?;
    Ok((
        if create {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(combos(db, Some(id))?.remove(0)),
    )
        .into_response())
}
async fn collection(State(app): State<App>, method: Method, body: Bytes) -> Response {
    app.store
        .run(move |db| {
            if method == Method::GET {
                return Ok(Json(json!({"combos":combos(db,None)?})).into_response());
            }
            let changes = match input("create", &body) {
                Ok(v) => v,
                Err(r) => return Ok(r),
            };
            let tx = db.unchecked_transaction()?;
            let response = persist(&tx, CATALOG["seed"].clone(), changes, true)?;
            tx.commit()?;
            Ok(response)
        })
        .await
        .unwrap_or_else(internal)
}
async fn item(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
    body: Bytes,
) -> Response {
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            if method == Method::DELETE {
                if tx.execute(
                    "DELETE FROM compression_combos WHERE id=? AND is_default=0",
                    [&id],
                )? == 0
                {
                    return Ok(fail(
                        StatusCode::NOT_FOUND,
                        "Compression combo not found or cannot delete default combo",
                    ));
                }
                tx.commit()?;
                return Ok(Json(json!({"ok":true})).into_response());
            }
            let Some(combo) = combos(&tx, Some(&id))?.pop() else {
                return Ok(missing());
            };
            if method == Method::GET {
                return Ok(Json(combo).into_response());
            }
            let changes = match input("update", &body) {
                Ok(v) => v,
                Err(r) => return Ok(r),
            };
            let response = persist(&tx, combo, changes, false)?;
            tx.commit()?;
            Ok(response)
        })
        .await
        .unwrap_or_else(internal)
}
async fn assignments(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
    body: Bytes,
) -> Response {
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM compression_combos WHERE id=?)",[&id],|r|r.get::<_,bool>(0))?{return Ok(missing())}
        if method==Method::PUT{
            let changes=match input("assign",&body){Ok(v)=>v,Err(r)=>return Ok(r)};
            tx.execute("DELETE FROM compression_combo_assignments WHERE compression_combo_id=?",[&id])?;
            let mut seen=HashSet::new();
            for routing in changes["routingComboIds"].as_array().unwrap().iter().filter_map(Value::as_str){
                if seen.insert(routing) {
                    tx.execute("INSERT OR REPLACE INTO compression_combo_assignments(id,compression_combo_id,routing_combo_id,created_at) VALUES(?,?,?,?)",params![Uuid::new_v4().to_string(),id,routing,now()])?;
                }
            }
        }
        let rows=native::rows(&tx,"SELECT * FROM compression_combo_assignments WHERE compression_combo_id=? ORDER BY routing_combo_id",[id])?;
        tx.commit()?;
        Ok(Json(json!({"assignments":rows})).into_response())
    }).await.unwrap_or_else(internal)
}

pub(crate) fn read_config(db: &Connection, key: &str) -> Result<Value> {
    let mut config = CATALOG[key].clone();
    if let Some(stored) = dashboard::values(db, "compression")?.get(key) {
        merge(&mut config, stored);
    }
    if key == "defaults" {
        config["rtkConfig"] = rtk::normalize(&config["rtkConfig"])
    }
    if key == "defaults" && config["enginesExplicit"] != true {
        let combo = combos(db, None)?
            .into_iter()
            .find(|c| c["isDefault"] == true);
        let pipeline = combo.as_ref().and_then(|c| c["pipeline"].as_array());
        for (id, toggle) in config["engines"].as_object_mut().unwrap() {
            if !matches!(id.as_str(), "caveman" | "rtk" | "ultra" | "aggressive") {
                toggle["enabled"] = pipeline
                    .is_some_and(|steps| steps.iter().any(|step| step["engine"] == *id))
                    .into();
            }
        }
        for (id, source) in [
            ("caveman", "cavemanConfig"),
            ("rtk", "rtkConfig"),
            ("ultra", "ultra"),
        ] {
            config["engines"][id]["enabled"] = (config[source]["enabled"] == true).into();
            if id != "ultra" && config[source]["intensity"].is_string() {
                config["engines"][id]["level"] = config[source]["intensity"].clone();
            }
        }
        if let Some(engine) = CATALOG["plan"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["mode"] != "stacked" && e["mode"] == config["defaultMode"])
        {
            config["engines"][engine["id"].as_str().unwrap()]["enabled"] = true.into();
        }
    }
    Ok(config)
}

pub(crate) fn prepare_patch(config: &Value, patch: &mut Value) {
    patch.as_object_mut().unwrap().remove("enginesExplicit");
    if let Some(toggles) = patch.get_mut("engines").and_then(Value::as_object_mut) {
        toggles.retain(|name, _| config["engines"].get(name).is_some());
        patch["enginesExplicit"] = true.into();
    }
    if let Some(v) = patch.get("preserveSystemPrompt").and_then(Value::as_bool)
        && patch.get("preserveSystemPromptMode").is_none()
    {
        patch["preserveSystemPromptMode"] = if v { "always" } else { "never" }.into();
    }
}
pub(crate) fn merge(current: &mut Value, update: &Value) {
    if let (Some(fields), Some(incoming)) = (current.as_object_mut(), update.as_object()) {
        for (key, v) in incoming {
            merge(fields.entry(key).or_insert(Value::Null), v);
        }
    } else {
        *current = update.clone();
    }
}
async fn settings(State(app): State<App>, uri: Uri, method: Method, body: Bytes) -> Response {
    let rtk = uri.path().ends_with("/rtk/config");
    let access = uri.path().ends_with("mcp-accessibility");
    let key = if access { "accessibility" } else { "defaults" };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let mut config = read_config(&tx, key)?;
            if method == Method::PUT {
                let mut patch = match if access {
                    input("accessibility", &body)
                } else {
                    rtk::settings_input(&body, rtk)
                } {
                    Ok(v) => v,
                    Err(r) => return Ok(r),
                };
                if access {
                    if patch["maxTextChars"].as_u64().is_some_and(|v| v < 600) {
                        patch["maxTextChars"] = CATALOG[key]["maxTextChars"].clone();
                    }
                } else {
                    prepare_patch(&config, &mut patch);
                }
                merge(&mut config, &patch);
                if config["lite"].get("maxToolLength") == Some(&Value::Null) {
                    config["lite"]
                        .as_object_mut()
                        .unwrap()
                        .remove("maxToolLength");
                }
                native::put(&tx, "compression", key, &config)?;
                config = read_config(&tx, key)?;
                tx.commit()?;
            }
            if rtk {
                config = config["rtkConfig"].take();
            }
            Ok(Json(config).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

async fn deprecated() -> Response {
    (StatusCode::GONE, Json(&CATALOG["deprecated"])).into_response()
}
async fn default_plan(State(app): State<App>) -> Response {
    app.store
        .run(|db| {
            let config = read_config(db, "defaults")?;
            let mut selected: Vec<_> = CATALOG["plan"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| {
                    config["enabled"] == true
                        && config["engines"][e["id"].as_str().unwrap()]["enabled"] == true
                })
                .collect();
            selected.sort_by_key(|e| e["priority"].as_i64());
            let mode = match selected.as_slice() {
                [] => "off",
                [one] => one["mode"].as_str().unwrap(),
                _ => "stacked",
            };
            let mut pipeline = vec![];
            if mode == "stacked" {
                for e in selected {
                    let id = e["id"].as_str().unwrap();
                    let mut step = json!({"engine":id});
                    if let Some(level) = config["engines"][id]["level"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                    {
                        step["intensity"] = level.into();
                    }
                    pipeline.push(step);
                }
            }
            Ok(Json(json!({"mode":mode,"pipeline":pipeline,"derived":true})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

async fn telemetry(State(app): State<App>) -> Response {
    app.store.run(|db|{
        let mut summary=db.query_row("SELECT count(*),coalesce(sum(max(tokens_before-tokens_after,0)),0),
            count(nullif(output_styles,'')),count(nullif(output_style_bypass,'')),coalesce(sum(output_tokens),0)
            FROM compression_run_telemetry",[],|row|Ok(json!({
            "totalRuns":row.get::<_,i64>(0)?,"totalTokensSaved":row.get::<_,i64>(1)?,
            "runsWithStyles":row.get::<_,i64>(2)?,"bypassCount":row.get::<_,i64>(3)?,
            "totalOutputTokens":row.get::<_,i64>(4)?
        })))?;
        let mut styles=std::collections::BTreeMap::<String,u64>::new();
        let mut stmt=db.prepare("SELECT output_styles FROM compression_run_telemetry WHERE output_styles IS NOT NULL")?;
        for cell in stmt.query_map([],|r|r.get::<_,String>(0))? {
            if let Ok(items)=serde_json::from_str::<Vec<Value>>(&cell?) {
                for style in items.iter().filter_map(|v|v["id"].as_str()) {
                    *styles.entry(style.to_owned()).or_default()+=1;
                }
            }
        }
        summary["appliedStyleCounts"]=json!(styles);
        Ok(Json(summary).into_response())
    }).await.unwrap_or_else(internal)
}
