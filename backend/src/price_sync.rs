use super::*;
use axum::{extract::Query, http::Method};
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, sync::LazyLock};
use tokio::sync::watch;

type Catalog = BTreeMap<String, BTreeMap<String, Value>>;
static ALIASES: LazyLock<BTreeMap<String, BTreeMap<String, Vec<String>>>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../assets/price-aliases.json")).unwrap());
#[derive(Clone, Copy)]
enum Source {
    Lite,
    Models,
}
impl Source {
    fn ns(self) -> &'static str {
        match self {
            Self::Lite => "pricing_synced",
            Self::Models => "models_dev_pricing",
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Lite => "litellm",
            Self::Models => "modelsDev",
        }
    }
    fn prefix(self) -> &'static str {
        match self {
            Self::Lite => "PRICING_SYNC",
            Self::Models => "MODELS_DEV_SYNC",
        }
    }
    fn url(self) -> &'static str {
        match self {
            Self::Lite => {
                "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json"
            }
            Self::Models => "https://models.dev/api.json",
        }
    }
    fn interval(self) -> u64 {
        env::var(format!("{}_INTERVAL", self.prefix()))
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|s| (1..=31536000).contains(s))
            .unwrap_or(86400)
    }
    fn control(self, app: &App) -> &watch::Sender<bool> {
        let timers = &app.server.as_ref().unwrap().prices;
        match self {
            Self::Lite => &timers.lite,
            Self::Models => &timers.models,
        }
    }
}
pub struct Timers {
    lite: watch::Sender<bool>,
    models: watch::Sender<bool>,
}
impl Default for Timers {
    fn default() -> Self {
        let timer = |s: Source| {
            watch::channel(env::var(format!("{}_ENABLED", s.prefix())).as_deref() == Ok("true")).0
        };
        Self {
            lite: timer(Source::Lite),
            models: timer(Source::Models),
        }
    }
}
pub fn start(app: &App) {
    for source in [Source::Lite, Source::Models] {
        let mut enabled = source.control(app).subscribe();
        let mut shutdown = app.server.as_ref().unwrap().shutdown.subscribe();
        let weak = Arc::downgrade(app);
        tokio::spawn(async move {
            loop {
                let active = *enabled.borrow_and_update();
                tokio::select! {
                    _=shutdown.changed()=>break,
                    r=enabled.changed()=>if r.is_err(){break},
                    _=tokio::time::sleep(Duration::from_secs(source.interval())),if active=>{
                        let Some(state)=weak.upgrade() else{break};
                        tokio::select!{
                            _=shutdown.changed()=>break,
                            result=sync(&state,source,false,true)=>if let Err(e)=result{eprintln!("Pricing sync failed: {e}")},
                        }
                    }
                }
            }
        });
    }
}
pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/pricing/sync", get(handle).post(handle).delete(handle))
        .route("/api/settings/models-dev", get(handle).post(handle))
}
fn put(out: &mut Catalog, source: Source, provider: &str, model: &str, entry: Value) {
    if provider.is_empty() || model.is_empty() {
        return;
    }
    if let Some(ids) = ALIASES[source.name()].get(provider) {
        for id in ids {
            out.entry(id.clone())
                .or_default()
                .insert(model.into(), entry.clone());
        }
    } else {
        out.entry(provider.into())
            .or_default()
            .insert(model.into(), entry);
    }
}
fn rate(cost: &Value, source: Source) -> Option<Value> {
    let fields = match source {
        Source::Lite => [
            "input_cost_per_token",
            "output_cost_per_token",
            "cache_read_input_token_cost",
            "cache_creation_input_token_cost",
            "",
        ],
        Source::Models => ["input", "output", "cache_read", "cache_write", "reasoning"],
    };
    let mut entry = json!({"output":0});
    for (name, key) in ["input", "output", "cached", "cache_creation", "reasoning"]
        .into_iter()
        .zip(fields)
    {
        if let Some(n) = cost[key].as_f64().filter(|n| *n >= 0.0) {
            let number = match source {
                Source::Lite => (n * 1e9).round() / 1000.,
                Source::Models => n,
            };
            if number.is_finite() {
                entry[name] = number.into()
            }
        }
    }
    if matches!(source, Source::Lite) {
        let mut priced =
            cost["input_cost_per_token"].is_number() || cost["output_cost_per_token"].is_number();
        for field in [
            "input_cost_per_second",
            "output_cost_per_second",
            "input_cost_per_image",
            "output_cost_per_image",
            "input_cost_per_pixel",
            "output_cost_per_pixel",
            "input_cost_per_character",
            "output_cost_per_character",
            "input_cost_per_video_per_second",
            "output_cost_per_video_per_second",
            "search_unit_cost",
            "ocr_cost_per_page",
            "ocr_cost_per_annotated_page",
        ] {
            if cost[field].is_number() {
                entry[field] = cost[field].clone();
                priced = true;
            }
        }
        if entry.get("ocr_cost_per_annotated_page").is_none()
            && cost["annotation_cost_per_page"]
                .as_f64()
                .is_some_and(|v| v >= 0.)
        {
            entry["ocr_cost_per_annotated_page"] = cost["annotation_cost_per_page"].clone();
            priced = true;
        }
        if !priced {
            return None;
        }
        if let Some(mode) = cost["mode"].as_str().filter(|m| !m.is_empty()) {
            entry["mode"] = json!(mode);
        }
        if entry.get("input").is_none() {
            entry["input"] = json!(0);
        }
    }
    entry.get("input")?;
    Some(entry)
}
fn convert(raw: &Value, source: Source, capabilities: bool) -> Result<(Catalog, Catalog)> {
    let mut prices = Catalog::new();
    let mut caps = Catalog::new();
    for (key, item) in raw
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Invalid pricing response"))?
    {
        match source {
            Source::Lite => {
                if let (Some(id), Some(price)) =
                    (item["litellm_provider"].as_str(), rate(item, source))
                {
                    put(
                        &mut prices,
                        source,
                        id,
                        key.split_once('/').map_or(key.as_str(), |(_, name)| name),
                        price,
                    );
                }
            }
            Source::Models => {
                let Some(models) = item["models"].as_object() else {
                    continue;
                };
                for (id, model) in models {
                    if let Some(price) = rate(&model["cost"], source) {
                        put(&mut prices, source, key, id, price);
                    }
                    if !capabilities {
                        continue;
                    }
                    let mut cap = json!({});
                    for field in [
                        "tool_call",
                        "reasoning",
                        "attachment",
                        "structured_output",
                        "temperature",
                        "release_date",
                        "last_updated",
                        "status",
                        "family",
                        "open_weights",
                    ] {
                        cap[field] = model[field].clone()
                    }
                    for kind in ["input", "output"] {
                        cap[format!("modalities_{kind}")] = json!(
                            model["modalities"][kind]
                                .as_array()
                                .map_or_else(|| "[]".into(), |v| json!(v).to_string())
                        );
                    }
                    for kind in ["context", "input", "output"] {
                        cap[format!("limit_{kind}")] = model["limit"][kind].clone()
                    }
                    cap["knowledge_cutoff"] = model["knowledge"].clone();
                    cap["interleaved_field"] = if model["interleaved"] == true {
                        json!("reasoning_content")
                    } else {
                        model["interleaved"]["field"].clone()
                    };
                    put(&mut caps, source, key, id, cap);
                }
            }
        }
    }
    ensure!(!prices.is_empty(), "Empty price catalog");
    Ok((prices, caps))
}
fn persist(
    db: &Connection,
    src: Source,
    prices: Catalog,
    caps: Option<Catalog>,
    mut status: Value,
) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute("DELETE FROM key_value WHERE namespace=?", [src.ns()])?;
    for (provider, models) in prices {
        native::put(&tx, src.ns(), &provider, &json!(models))?
    }
    let now = chrono::Utc::now().to_rfc3339();
    if let Some(caps) = caps {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS model_capabilities(provider TEXT NOT NULL,model_id TEXT NOT NULL,tool_call BOOLEAN,reasoning BOOLEAN,attachment BOOLEAN,structured_output BOOLEAN,temperature BOOLEAN,modalities_input TEXT,modalities_output TEXT,knowledge_cutoff TEXT,release_date TEXT,last_updated TEXT,status TEXT,family TEXT,open_weights BOOLEAN,limit_context INTEGER,limit_input INTEGER,limit_output INTEGER,interleaved_field TEXT,last_synced TEXT,PRIMARY KEY(provider,model_id));DELETE FROM model_capabilities;")?;
        let mut stmt=tx.prepare("INSERT INTO model_capabilities(provider,model_id,tool_call,reasoning,attachment,structured_output,temperature,modalities_input,modalities_output,knowledge_cutoff,release_date,last_updated,status,family,open_weights,limit_context,limit_input,limit_output,interleaved_field,last_synced)
            VALUES(?1,?2,?3->>'tool_call',?3->>'reasoning',?3->>'attachment',?3->>'structured_output',?3->>'temperature',?3->>'modalities_input',?3->>'modalities_output',?3->>'knowledge_cutoff',?3->>'release_date',?3->>'last_updated',?3->>'status',?3->>'family',?3->>'open_weights',?3->>'limit_context',?3->>'limit_input',?3->>'limit_output',?3->>'interleaved_field',?4)")?;
        for (provider, models) in caps {
            for (model, v) in models {
                stmt.execute(params![provider, model, v.to_string(), now])?;
            }
        }
    }
    status["lastSync"] = now.into();
    native::put(&tx, "nativePriceSync", src.ns(), &status)?;
    tx.commit()?;
    Ok(())
}
pub(crate) fn catalog_version(db: &Connection) -> Result<String> {
    let status = dashboard::values(db, "nativePriceSync")?;
    let sync = status
        .get(Source::Models.ns())
        .and_then(|s| s["lastSync"].as_str())
        .unwrap_or("static");
    Ok(format!("model-metadata-v1:{sync}"))
}
pub(crate) fn lite_url() -> &'static str {
    Source::Lite.url()
}
pub(crate) async fn pricing(app: &App, dry: bool, url: &str) -> Result<Value> {
    sync_url(app, Source::Lite, dry, false, url).await
}
async fn sync(app: &App, source: Source, dry: bool, with_caps: bool) -> Result<Value> {
    sync_url(app, source, dry, with_caps, source.url()).await
}
async fn sync_url(
    app: &App,
    source: Source,
    dry: bool,
    with_caps: bool,
    url: &str,
) -> Result<Value> {
    let mut response = app
        .client
        .get(crate::endpoint(url))
        .timeout(Duration::from_secs(30))
        .send()
        .await?
        .error_for_status()?;
    let mut body = vec![];
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len() + chunk.len() <= 32 * 1024 * 1024,
            "Pricing response too large"
        );
        body.extend_from_slice(&chunk);
    }
    app.store.run(move|db|{
        let (prices,caps)=convert(&serde_json::from_slice(&body)?,source,with_caps)?;
        let count=|v:&Catalog|v.values().map(BTreeMap::len).sum::<usize>();
        let mut result=json!({"success":true,"dryRun":dry,"source":source.name(),"modelCount":count(&prices),"providerCount":prices.len(),"capabilityCount":count(&caps)});
        if matches!(source,Source::Lite){result.as_object_mut().unwrap().remove("capabilityCount");}
        if dry{
            result["data"]=match source{Source::Lite=>json!(prices),Source::Models=>json!({"pricing":prices,"capabilities":caps})}
        }else{
            persist(db,source,prices,(matches!(source,Source::Models)&&with_caps).then_some(caps),result.clone())?;
        }
        Ok(result)
    }).await
}
async fn handle(
    State(app): State<App>,
    method: Method,
    uri: axum::http::Uri,
    Query(q): Query<BTreeMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    let models = uri.path().ends_with("models-dev");
    let src = if models { Source::Models } else { Source::Lite };
    if method == Method::POST {
        let Ok(data) = serde_json::from_slice::<Value>(&body) else {
            return bad("Invalid JSON");
        };
        if !data.is_object()
            || ["dryRun", "syncCapabilities"]
                .iter()
                .any(|k| data.get(*k).is_some_and(|v| !v.is_boolean()))
        {
            return bad("Invalid sync options");
        }
        if models {
            match data["action"].as_str() {
                Some(action @ ("start" | "stop")) => {
                    let active = action == "start";
                    src.control(&app).send_replace(active);
                    return Json(json!({"success":true,"message":if active{"Periodic sync started"}else{"Periodic sync stopped"}})).into_response();
                }
                Some("sync") => {}
                _ => return bad("Unknown action"),
            }
        } else if let Some(sources) = data.get("sources") {
            let Some(list) = sources.as_array().filter(|items| !items.is_empty()) else {
                return bad("Expected at least one pricing source");
            };
            let issues:Vec<_>=list.iter().enumerate().filter(|(_,v)|*v!="litellm").map(|(i,_)|json!({"field":format!("sources.{i}"),"message":r#"Invalid input: expected "litellm""#})).collect();
            if !issues.is_empty() {
                return validation::invalid(issues);
            }
        }
        return match sync(
            &app,
            src,
            data["dryRun"] == true,
            data["syncCapabilities"] != false,
        )
        .await
        {
            Ok(v) => Json(v).into_response(),
            Err(e) => {
                eprintln!("Pricing sync failed: {e}");
                (StatusCode::BAD_GATEWAY,Json(json!({"success":false,"error":"Pricing data unavailable","modelCount":0,"providerCount":0}))).into_response()
            }
        };
    }
    if models && q.get("action").map(String::as_str) != Some("status") {
        return bad("Expected action=status");
    }
    let enabled = *src.control(&app).borrow();
    app.store.run(move|db|{
        if method==Method::DELETE{
            let tx=db.unchecked_transaction()?;
            tx.execute("DELETE FROM key_value WHERE namespace=?1 OR (namespace='nativePriceSync' AND key=?1)",[src.ns()])?;
            tx.commit()?;
            return Ok(Json(json!({"success":true,"message":"Synced pricing data cleared"})).into_response())
        }
        let last=dashboard::values(db,"nativePriceSync")?.remove(src.ns()).unwrap_or_default();
        let mut view=json!({"enabled":enabled,"lastSync":last["lastSync"],"lastSyncModelCount":last["modelCount"].as_u64().unwrap_or(0),"intervalMs":src.interval()*1000,"nextSync":null});
        if !models {view["sources"]=json!([src.name()]);} else {
            view["lastSyncCapabilityCount"]=last["capabilityCount"].as_u64().unwrap_or(0).into();
            let (p,m):(i64,i64)=db.query_row("SELECT count(*),coalesce(sum((SELECT count(*) FROM json_each(k.value))),0) FROM key_value k WHERE namespace=?",[src.ns()],|r|Ok((r.get(0)?,r.get(1)?)))?;
            view["providerCount"]=p.into();
            view["modelCount"]=m.into();
            let exists:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='model_capabilities')",[],|r|r.get(0))?;
            view["capabilityCount"]=if exists{db.query_row("SELECT count(*) FROM model_capabilities",[],|r|r.get::<_,u64>(0))?}else{0}.into();
        }
        Ok(Json(view).into_response())
    }).await.unwrap_or_else(internal)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layer_prices_and_capabilities() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE key_value(namespace TEXT,key TEXT,value TEXT,PRIMARY KEY(namespace,key));")?;
        let data = json!({"openai/test":{"mode":"chat","litellm_provider":"openai","input_cost_per_token":0.000002},"openai/other":{"mode":"embedding","litellm_provider":"openai","input_cost_per_token":1.0}});
        let (p, _) = convert(&data, Source::Lite, false)?;
        assert_eq!(p["cx"].len(), 2);
        assert_eq!(p["cx"]["other"]["mode"], "embedding");
        assert_eq!(
            rate(&json!({"annotation_cost_per_page":0}), Source::Lite),
            Some(json!({"input":0,"output":0,"ocr_cost_per_annotated_page":0}))
        );
        assert_eq!(
            rate(
                &json!({"annotation_cost_per_page":1,"ocr_cost_per_annotated_page":0,"mode":"ocr"}),
                Source::Lite
            )
            .unwrap()["ocr_cost_per_annotated_page"],
            0
        );
        persist(&db, Source::Lite, p, None, json!({}))?;
        let charge = || billing::charge(&db, None, "cx", "test", 1000000, 0).map(|v| v.amount);
        assert_eq!(charge()?, 2.);
        assert_eq!(catalog_version(&db)?, "model-metadata-v1:static");
        let data = json!({"openai":{"models":{"test":{"cost":{"input":3},"tool_call":true,"limit":{"context":2048}}}}});
        let (p, c) = convert(&data, Source::Models, true)?;
        persist(&db, Source::Models, p, Some(c), json!({}))?;
        assert_eq!(charge()?, 3.);
        let version = catalog_version(&db)?;
        chrono::DateTime::parse_from_rfc3339(version.strip_prefix("model-metadata-v1:").unwrap())?;
        assert_eq!(
            db.query_row(
                "SELECT limit_context FROM model_capabilities WHERE provider='cx' AND tool_call",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            2048
        );
        native::put(&db, "pricing", "cx", &json!({"test":{"input":4}}))?;
        assert_eq!(charge()?, 4.);
        native::put(&db, "pricing", "cx", &json!({"test":{"output":7}}))?;
        assert_eq!(
            billing::estimate(&db, "cx", "test", 1000000, 1000000)?,
            Some(10.)
        );
        assert_eq!(billing::prices(&db)?["cx"]["test"]["output"], 7);
        assert!(convert(&json!({}), Source::Models, true).is_err());
        Ok(())
    }
}
