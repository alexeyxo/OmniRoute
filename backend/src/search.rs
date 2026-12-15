mod cache;
mod providers;
mod social;
use super::*;
pub use cache::Cache;
use cache::Lookup;
use rusqlite::params;
use std::{collections::BTreeMap, sync::LazyLock};
pub static PROVIDERS: LazyLock<BTreeMap<String, Value>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../assets/search.json")).unwrap());
pub fn routes() -> Router<App> {
    let mut r = Router::new()
        .route("/api/v1/search/analytics", get(analytics))
        .route("/v1/search/analytics", get(analytics));
    for path in ["/v1/search", "/api/v1/search", "/v1/v1/search", "/search"] {
        r = r.route(path, get(list).post(search));
    }
    r
}
async fn list(State(app): State<App>) -> Response {
    match app.store.run(|db| directory(db, false)).await {
        Ok(data) => Json(data).into_response(),
        Err(e) => internal(e),
    }
}

pub(crate) fn directory(db: &rusqlite::Connection, dashboard: bool) -> Result<Value> {
    let mut providers = vec![];
    let mut data = vec![];
    let created = routing::timestamp();
    let settings = dashboard::values(db, "settings")?;
    let blocked = settings.get("blockedProviders").and_then(Value::as_array);
    let mut status=db.prepare("SELECT max(CASE WHEN unixepoch(rate_limited_until)>unixepoch() THEN 1 ELSE 2 END)
        FROM provider_connections WHERE provider=?1 AND is_active=1 AND coalesce(test_status,'') NOT IN ('expired','banned')")?;
    for item in billing::PUBLIC["searchCatalog"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let id = item["id"].as_str().unwrap();
        let base = id.strip_suffix("-search").unwrap_or(id);
        if !dashboard
            && (item["kind"] != "search"
                || item["disabled"] == true
                || blocked.is_some_and(|b| {
                    b.iter()
                        .any(|v| v == id || v == base || v == &billing::PUBLIC["aliases"][id])
                }))
        {
            continue;
        }
        if dashboard {
            let mut row = item.clone();
            let props = row.as_object_mut().unwrap();
            props.remove("disabled");
            props.remove("fallbacks");
            let mut best = 0;
            for provider in std::iter::once(id).chain(
                item["fallbacks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            ) {
                let state: Option<i32> = status.query_row([provider], |r| r.get(0))?;
                best = best.max(state.unwrap_or_default());
            }
            row["status"] = json!(match best {
                2 => "configured",
                1 => "rate_limited",
                _ => "missing",
            });
            row["configureHref"] = json!("/dashboard/providers");
            providers.push(row);
        }
        data.push(json!({"id":id,"name":item["name"],"object":"search_provider","created":created,"search_types":item.get("searchTypes").cloned().unwrap_or(json!([]))}));
    }
    Ok(if dashboard {
        json!({"providers":providers,"data":data})
    } else {
        json!({"object":"list","data":data})
    })
}
async fn analytics(State(app): State<App>, key: Option<axum::Extension<keys::Policy>>) -> Response {
    let id = key.map(|k| k.0.id);
    let op = move |db: &rusqlite::Connection| -> Result<Response> {
        let filter = "FROM call_logs WHERE path='/v1/search' AND (?1 IS NULL OR api_key_id=?1)";
        let mut summary=native::rows(db,&format!("SELECT count(*) total,count(*) FILTER(WHERE date(timestamp)=date('now')) today,count(*) FILTER(WHERE status>=400) errors,coalesce(avg(duration),0) avg_duration_ms,count(*) FILTER(WHERE response_body='{{\"cached\":true}}') cached {filter}"),[&id])?.pop().unwrap();
        let mut cost = 0.;
        let mut providers = json!({});
        for r in native::rows(
            db,
            &format!(
                "SELECT provider,count(*) count {filter} AND status<400 AND coalesce(response_body,'')<>'{{\"cached\":true}}' AND provider IS NOT NULL GROUP BY provider"
            ),
            [&id],
        )? {
            let p = r["provider"].as_str().unwrap();
            let price = PROVIDERS
                .get(p)
                .and_then(|v| v["costPerQuery"].as_f64())
                .unwrap_or_default()
                * r["count"].as_f64().unwrap();
            providers[p] = json!({"count":r["count"],"costUsd":price});
            cost += price;
        }
        summary["freeTier"] = billing::PUBLIC["freeTier"].clone();
        summary["byProvider"] = providers;
        summary["totalCostUsd"] = cost.into();
        let total = summary["total"].as_f64().unwrap_or_default().max(1.);
        summary["cacheHitRate"] =
            json!((summary["cached"].as_f64().unwrap_or_default() * 100. / total).round() as u64);
        summary["last24h"] = json!(native::rows(
            db,
            &format!(
                "SELECT strftime('%Y-%m-%dT%H:00Z',timestamp) hour,count(*) count {filter} AND unixepoch(timestamp)>unixepoch()-86400 GROUP BY hour"
            ),
            [id]
        )?);
        Ok(Json(summary).into_response())
    };
    app.store.run(op).await.unwrap_or_else(internal)
}
fn normalize(payload: &Value, limit: usize, provider: &str) -> Vec<Value> {
    let now = chrono::Utc::now().to_rfc3339();
    let entries = [
        &payload["organic"],
        &payload["news"],
        &payload["web"]["results"],
        &payload["results"],
    ]
    .into_iter()
    .find_map(Value::as_array);
    entries.into_iter().flatten().take(limit).enumerate().map(|(i,row)|{
        let url=row["url"].as_str().or_else(||row["link"].as_str()).unwrap_or_default();
        let snippet=["snippet","description","content","text"].iter().find_map(|k|row[k].as_str()).unwrap_or_default();
        json!({"url":url,"title":row["title"],"position":i+1,"display_url":url.split_once("://").map_or(url,|(_,host)|host),"snippet":snippet,"score":row["score"],"published_at":row.get("publishedDate").or_else(||row.get("date")),"favicon_url":row.get("favicon_url").or_else(||row.get("favicon")),"content":null,
        "metadata":{"author":row["author"],"language":null,"source_type":row["source_type"],"image_url":row["image_url"]},
        "citation":{"provider":provider,"retrieved_at":now,"rank":i+1},"provider_raw":null})
    }).collect()
}
pub async fn search(
    State(app): State<App>,
    policy: Option<axum::Extension<keys::Policy>>,
    fixture: Option<axum::Extension<AudioFixturePort>>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(axum::Extension(AudioFixturePort(port))) = fixture {
        let mut registry = PROVIDERS.clone();
        for entry in registry.values_mut() {
            entry["baseUrl"] = json!(format!("http://127.0.0.1:{port}/fixture/search"));
        }
        return run(app, policy.map(|p| p.0), body, &registry).await;
    }
    run(app, policy.map(|p| p.0), body, &PROVIDERS).await
}
// The registry is compiled into the server. Tests use a separate loopback registry.
pub(crate) async fn run(
    app: App,
    policy: Option<keys::Policy>,
    mut body: Value,
    registry: &BTreeMap<String, Value>,
) -> Response {
    for (field, low, high) in [("max_results", 1, 100), ("offset", 0, u64::MAX)] {
        if let Some(v) = body.get_mut(field) {
            let Some(n) = v
                .as_u64()
                .or_else(|| v.as_str()?.parse().ok())
                .filter(|n| (low..=high).contains(n))
            else {
                return bad(format!("Invalid {field}"));
            };
            *v = json!(n);
        }
    }
    if body
        .get("search_type")
        .is_some_and(|v| !matches!(v.as_str(), Some("web" | "news" | "x")))
        || body.get("provider").is_some_and(|v| !v.is_string())
        || body
            .get("country")
            .is_some_and(|v| v.as_str().is_none_or(|s| s.chars().count() > 2))
        || body.get("language").is_some_and(|v| {
            v.as_str()
                .is_none_or(|s| !(2..=5).contains(&s.chars().count()))
        })
        || body
            .get("time_range")
            .is_some_and(|v| !matches!(v.as_str(), Some("any" | "day" | "week" | "month" | "year")))
        || body.get("filters").is_some_and(|v| !v.is_object())
        || ["include_domains", "exclude_domains"].iter().any(|k| {
            body["filters"].get(k).is_some_and(|v| {
                v.as_array().is_none_or(|a| {
                    a.len() > 20
                        || a.iter()
                            .any(|s| s.as_str().is_none_or(|t| t.chars().count() > 253))
                })
            })
        })
    {
        return bad("Invalid search parameters");
    }
    let Some(_) = body["query"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 500)
    else {
        return bad("Expected query (1 to 500 characters)");
    };
    let kind = body["search_type"].as_str().unwrap_or("web");
    let wanted = body["provider"].as_str();
    if wanted.is_some_and(|p| !registry.contains_key(p)) {
        return bad("Unknown search provider");
    }

    let accounts=match app.store.run(move|db|{
        let mut stmt=db.prepare("SELECT id,provider,api_key FROM provider_connections WHERE is_active=1 AND length(api_key)>0 AND auth_type='apikey' AND (provider LIKE '%-search' OR provider='perplexity') ORDER BY priority")?;
        Ok(stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
    }).await{Ok(v)=>v,Err(e)=>return internal(e)};
    let mut candidates = registry
        .iter()
        .filter(|(p, v)| {
            wanted.is_none_or(|w| w == p.as_str())
                && v["searchTypes"].as_array().unwrap().contains(&json!(kind))
                && policy
                    .as_ref()
                    .is_none_or(|k| k.allows(p) && k.provider.as_ref().is_none_or(|s| s == *p))
        })
        .filter_map(|(p, v)| {
            let account = accounts.iter().find(|(id, provider, _)| {
                (provider == p || p == "perplexity-search" && provider == "perplexity")
                    && policy
                        .as_ref()
                        .is_none_or(|k| k.connections.is_empty() || k.connections.contains(id))
            })?;
            Some((p, v, account))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|a, b| {
        a.1["costPerQuery"]
            .as_f64()
            .partial_cmp(&b.1["costPerQuery"].as_f64())
            .unwrap()
    });
    let mut failure = None;
    for (name, config, (conn, _, token)) in candidates.into_iter().take(2) {
        let response = attempt(&app, policy.as_ref(), &body, name, config, conn, token).await;
        if response.status().is_success() {
            return response;
        }
        let retry =
            wanted.is_none() && !matches!(response.status().as_u16(), 400 | 401 | 403 | 404);
        failure.get_or_insert(response);
        if !retry {
            break;
        }
    }
    failure.unwrap_or_else(|| bad("No available search provider"))
}
async fn attempt(
    app: &App,
    policy: Option<&keys::Policy>,
    body: &Value,
    name: &str,
    config: &Value,
    conn: &str,
    token: &str,
) -> Response {
    let token = match app.shared.as_ref().unwrap().decode(token.to_owned()) {
        Ok(t) => t,
        Err(e) => return internal(e),
    };
    let base = config["baseUrl"].as_str().unwrap();
    let limit = body["max_results"]
        .as_u64()
        .unwrap_or(5)
        .clamp(1, config["maxMaxResults"].as_u64().unwrap());
    let cache = &app.server.as_ref().unwrap().search;
    let k = cache::key(body, name, conn, policy, limit);
    let no_log = policy.as_ref().is_some_and(|p| p.no_log);
    let lookup = if no_log {
        Lookup::Bypass
    } else {
        cache.lookup(k).await
    };
    let start = std::time::Instant::now();
    let cost = config["costPerQuery"].as_f64().unwrap();
    let (status, mut result, cached, guard) = match lookup {
        Lookup::Hit(v) => (StatusCode::OK, v, true, None),
        lookup => {
            let req = providers::request(app, name, base, token, body, limit);
            let parsed = match req
                .timeout(Duration::from_millis(
                    config["timeoutMs"].as_u64().unwrap_or(10000).min(120000),
                ))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => resp
                    .json::<Value>()
                    .await
                    .map_err(|_| StatusCode::BAD_GATEWAY),
                Ok(resp) if resp.status().is_client_error() || resp.status().is_server_error() => {
                    Err(resp.status())
                }
                _ => Err(StatusCode::BAD_GATEWAY),
            };
            let guard = if let Lookup::Miss(g) = lookup {
                Some(g)
            } else {
                None
            };
            match parsed {
                Ok(v) => {
                    let converted;
                    let source = match name {
                        "x-search" | "xquik-search" => {
                            converted =
                                social::hits(&v, name, body["query"].as_str().unwrap_or_default());
                            &converted
                        }
                        _ => &v,
                    };
                    let results = normalize(source, limit as usize, name);
                    let total = match name {
                        "serper-search" => json!(v["searchParameters"]["totalResults"].as_u64()),
                        "brave-search" => json!(v["web"]["totalCount"].as_u64()),
                        _ => json!(results.len()),
                    };
                    let ms = start.elapsed().as_millis() as u64;
                    (
                        StatusCode::OK,
                        json!({"provider":name,"results":results,"answer":v["answer"],"metrics":{"response_time_ms":ms,"upstream_latency_ms":ms,"total_results_available":total},"errors":[]}),
                        false,
                        guard,
                    )
                }
                Err(status) => (status, Value::Null, false, guard),
            }
        }
    };
    let ms = start.elapsed().as_millis() as u64;
    let amount = if cached || !status.is_success() {
        0.
    } else {
        cost
    };
    if !no_log {
        let connection = conn.to_owned();
        let name = name.to_owned();
        let key = policy.as_ref().map(|p| p.id.clone());
        let detail = body.clone();
        let logged=app.store.run(move|db|{
            let tx=db.unchecked_transaction()?;
            let request=if reports::pipeline_enabled(dashboard::values(&tx,"settings")?.get("call_log_pipeline_enabled")){
                Some(detail.to_string())
            }else{None};
            if let Some(id)=&key && amount>0.{
                tx.execute("INSERT INTO domain_cost_history(api_key_id,cost,timestamp) VALUES(?,?,unixepoch()*1000)",params![id,amount])?;
            }
            tx.execute("INSERT INTO call_logs(id,timestamp,method,path,status,provider,connection_id,duration,api_key_id,request_type,request_body,response_body) VALUES(?,datetime('now'),'POST','/v1/search',?,?,?,?,?,'search',?,?)",params![uuid::Uuid::new_v4().to_string(),status.as_u16(),name,connection,ms,key,request,json!({"cached":cached}).to_string()])?;
            tx.commit()?;
            Ok(())
        }).await;
        if let Err(e) = logged {
            return internal(e);
        }
    } else if let Some(p) = policy
        && amount > 0.
    {
        let id = p.id.clone();
        if let Err(e)=app.store.run(move|db|{
            db.execute("INSERT INTO domain_cost_history(api_key_id,cost,timestamp) VALUES(?,?,unixepoch()*1000)",params![id,amount])?;
            Ok(())
        }).await{return internal(e)}
    }
    if !status.is_success() {
        return error(status, "Search provider failed");
    }
    if let Some(lock) = guard {
        let ttl = config["cacheTTLMs"].as_u64().unwrap_or(300000);
        cache
            .save(k, &result, Duration::from_millis(ttl), lock)
            .await;
    }
    result["id"] = json!(format!("search-{}", uuid::Uuid::new_v4()));
    result["query"] = json!(body["query"].as_str().unwrap().trim());
    result["cached"] = json!(cached);
    result["usage"] = json!({"queries_used":u8::from(!cached),"search_cost_usd":amount});
    Json(result).into_response()
}
#[test]
fn provider_results() {
    let items = normalize(
        &json!({"organic":[{"link":"https://example.org","snippet":"sample"},{"link":"other"}]}),
        1,
        "serper-search",
    );
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["display_url"], "example.org");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    async fn read(response: Response) -> Value {
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
    }
    // Use the actual search handler with a local provider registry. The deployed
    // binary never honors an environment variable for redirecting search keys.
    #[tokio::test]
    async fn paired_search_contract() -> Result<()> {
        let mock=Router::new().route("/search",post(|Json(body):Json<Value>|async move{
            assert_eq!(body["q"],"local fixture");
            assert_eq!(body["num"],1);
            Json(json!({"organic":[{"position":1,"title":"Fixture","link":"https://example.org/","snippet":"local result"}]}))
        }));
        let mock=mock.route("/x",post(|Json(body):Json<Value>|async move {
            assert_eq!(body["tools"][0]["type"],"x_search");
            assert_eq!(body["input"],"social");
            Json(json!({"citations":["https://x.com/sample/status/42","https://example.org/"],"output_text":"Example"}))
        })).route("/xquik",get(|axum::extract::Query(q):axum::extract::Query<BTreeMap<String,String>>|async move{
            assert_eq!(q["q"],"social");
            assert_eq!(q["limit"],"1");
            Json(json!({"tweets":[{"id":"42","author":{"username":"sample"},"text":"Example"}]}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let handle = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let data = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let server = bootstrap::init(&data, 0)?;
        let app = build_state(
            None,
            None,
            Some(data.join("storage.sqlite").to_string_lossy().into_owned()),
            Some(server.storage.clone()),
            Some(server),
        )?;
        app.store.run(|db|{
            db.execute_batch("INSERT INTO provider_connections(id,provider,auth_type,api_key,created_at,updated_at) VALUES ('s','serper-search','apikey','test-only',datetime('now'),datetime('now'))")?;
            Ok(())
        }).await?;
        let mut registry = PROVIDERS.clone();
        for (name, path) in [("x-search", "x"), ("xquik-search", "xquik")] {
            app.store.run(move|db|{
                db.execute("INSERT INTO provider_connections(id,provider,auth_type,api_key,created_at,updated_at) VALUES (?1,?1,'apikey','test-only',datetime('now'),datetime('now'))",[name])?;
                Ok(())
            }).await?;
            registry.get_mut(name).unwrap()["baseUrl"] = json!(base.clone() + "/" + path);
            let v = read(
                run(
                    app.clone(),
                    None,
                    json!({"query":"social","provider":name,"max_results":1,"search_type":"x"}),
                    &registry,
                )
                .await,
            )
            .await;
            let hit = &v["results"][0];
            assert_eq!(hit["title"], "@sample");
            assert_eq!(hit["url"], "https://x.com/sample/status/42");
            assert_eq!(hit["snippet"], "Example");
        }
        registry.get_mut("serper-search").unwrap()["baseUrl"] = json!(base);
        let resp = run(
            app,
            None,
            json!({"query":"local fixture","provider":"serper-search","max_results":1}),
            &registry,
        )
        .await;
        let status = resp.status().as_u16();
        let mime = resp.headers()["content-type"].to_str()?.to_string();
        let value = read(resp).await;
        assert_eq!(value["results"][0]["title"], "Fixture");
        println!(
            "PAIRED_SEARCH {}",
            json!({"status":status,"mime":mime,"v":value})
        );
        handle.abort();
        std::fs::remove_dir_all(data)?;
        Ok(())
    }
    #[tokio::test]
    async fn fallback_and_accounting() -> Result<()> {
        let mock=Router::new()
        .route("/search",post(||async{StatusCode::TOO_MANY_REQUESTS}))
        .route("/web/search",get(|h:axum::http::HeaderMap,axum::extract::Query(q):axum::extract::Query<BTreeMap<String,String>>|async move{
            assert_eq!(h["x-subscription-token"],"brave-only");
            assert_eq!(q["country"],"US");
            Json(json!({"web":{"results":[{"title":"one","url":"https://example.org"}]}}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let handle = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let registry = PROVIDERS
            .iter()
            .map(|(p, v)| {
                let mut cfg = v.clone();
                cfg["baseUrl"] = json!(base);
                (p.clone(), cfg)
            })
            .collect();
        let data = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let server = bootstrap::init(&data, 0)?;
        let app = build_state(
            None,
            None,
            Some(data.join("storage.sqlite").to_string_lossy().into_owned()),
            Some(server.storage.clone()),
            Some(server),
        )?;
        app.store.run(|db|{
        db.execute_batch("INSERT INTO provider_connections(id,provider,auth_type,api_key,created_at,updated_at) VALUES ('s','serper-search','apikey','serper-only',datetime('now'),datetime('now')),('b','brave-search','apikey','brave-only',datetime('now'),datetime('now'));")?;
        Ok(())
    }).await?;
        let mut policy = keys::Policy {
            exclusive: false,
            restrictions: Default::default(),
            token_limits: false,
            groups: None,
            quotas: Default::default(),
            budget_denial: None,
            billing_team: None,
            id: "test-key".into(),
            name: "".into(),
            no_log: false,
            provider: None,
            models: vec![],
            connections: vec![],
        };
        let mut body = json!({"query":"Example","country":"us"});
        let result =
            read(run(app.clone(), Some(policy.clone()), body.clone(), &registry).await).await;
        assert_eq!(result["provider"], "brave-search");
        assert_eq!(result["results"][0]["title"], "one");
        body["provider"] = json!("brave-search");
        let cached =
            read(run(app.clone(), Some(policy.clone()), body.clone(), &registry).await).await;
        assert_eq!(cached["cached"], true);
        assert_eq!(cached["usage"]["queries_used"], 0);
        assert_eq!(cached["usage"]["search_cost_usd"], 0.0);
        assert_ne!(result["id"], cached["id"]);
        let report =
            read(analytics(State(app.clone()), Some(axum::Extension(policy.clone()))).await).await;
        assert_eq!(report["cached"], 1);
        assert_eq!(report["errors"], 1);
        assert_eq!(report["total"], 3);
        assert_eq!(report["totalCostUsd"], result["usage"]["search_cost_usd"]);
        policy.no_log = true;
        let fresh = read(run(app.clone(), Some(policy), body.clone(), &registry).await).await;
        assert_eq!(fresh["cached"], false);
        body["provider"] = json!("serper-search");
        assert_eq!(run(app.clone(), None, body, &registry).await.status(), 429);
        app.store
            .run(|db| {
                assert_eq!(
                    db.query_row("SELECT count(*) FROM domain_cost_history", [], |r| r
                        .get::<_, usize>(0))?,
                    2
                );
                assert_eq!(
                    db.query_row("SELECT count(*) FROM call_logs", [], |r| r
                        .get::<_, usize>(0))?,
                    4
                );
                Ok(())
            })
            .await?;
        drop(app);
        handle.abort();
        std::fs::remove_dir_all(data)?;
        Ok(())
    }
}
