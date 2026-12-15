use super::*;
use anyhow::{Context, ensure};
use axum::body::{Body, to_bytes};
use reqwest::{Client, Url};
use std::time::Instant;

impl Config {
    fn url(&self, path: &str) -> Result<Url> {
        let host = self.host.trim_end_matches('/');
        let mut url = if host.starts_with("http://") || host.starts_with("https://") {
            Url::parse(host)?
        } else {
            Url::parse(&format!("http://{host}"))?
        };
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "Invalid Qdrant host"
        );
        if url.port().is_none() {
            url.set_port(Some(self.port))
                .map_err(|_| anyhow::anyhow!("Invalid Qdrant port"))?;
        }
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("Invalid Qdrant host"))?;
            segments.pop_if_empty();
            if path == "readyz" {
                segments.push(path);
            } else {
                ensure!(
                    !matches!(self.collection.as_str(), "" | "." | ".."),
                    "Invalid collection"
                );
                segments.push("collections").push(&self.collection);
                if !path.is_empty() {
                    segments.push("points").push(path);
                }
            }
        }
        if path == "delete" {
            url.set_query(Some("wait=true"));
        }
        Ok(url)
    }
    async fn send(
        &self,
        client: &Client,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<reqwest::Response> {
        let mut req = client
            .request(method, self.url(path)?)
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(15));
        if !self.key.is_empty() {
            req = req.header("api-key", &self.key);
        }
        if let Some(v) = body {
            req = req.json(&v);
        }
        req.send()
            .await
            .map_err(|_| anyhow::anyhow!("fetch failed"))
    }
    async fn failure(&self, r: reqwest::Response, limit: usize) -> String {
        let code = r.status().as_u16();
        let mut text = r.text().await.unwrap_or_default();
        if text.is_empty() {
            return format!("HTTP {code}");
        }
        if !self.key.is_empty() {
            text = text.replace(&self.key, "***");
        }
        text.chars().take(limit).collect()
    }
    async fn metadata(&self, client: &Client) -> Result<Option<Value>> {
        let r = self.send(client, Method::GET, "", None).await?;
        if r.status() == StatusCode::NOT_FOUND {
            return Ok(Some(json!({"exists":false})));
        }
        if !r.status().is_success() {
            return Ok(None);
        }
        let data = r.json::<Value>().await.unwrap_or_default();
        let vectors = &data["result"]["config"]["params"]["vectors"];
        if vectors["size"].is_number() {
            return Ok(Some(
                json!({"exists":true,"vectorSize":vectors["size"],"vectorName":null}),
            ));
        }
        Ok(vectors
            .as_object()
            .and_then(|v| v.iter().next())
            .filter(|(_, v)| v["size"].is_number())
            .map(|(name, v)| json!({"exists":true,"vectorSize":v["size"],"vectorName":name})))
    }
    pub(super) async fn health(&self, client: &Client) -> Value {
        if self.host.is_empty() {
            return json!({"ok":false,"latencyMs":0,"error":"not_configured"});
        }
        let begin = Instant::now();
        let result = async {
            let r = self.send(client, Method::GET, "readyz", None).await?;
            let latency = begin.elapsed().as_millis();
            if !r.status().is_success() {
                return Ok(
                    json!({"ok":false,"latencyMs":latency,"error":self.failure(r,200).await}),
                );
            }
            let mut out = json!({"ok":true,"latencyMs":latency});
            if let Some(info) = self.metadata(client).await? {
                out["collection"] = info;
            }
            Ok::<_, anyhow::Error>(out)
        }
        .await;
        result.unwrap_or_else(
            |e| json!({"ok":false,"latencyMs":begin.elapsed().as_millis(),"error":e.to_string()}),
        )
    }
    async fn purge(&self, client: &Client) -> Result<u64> {
        ensure!(self.enabled && !self.host.is_empty(), "not_configured");
        let now = chrono::Utc::now().timestamp();
        let filter = json!({"must":[{"key":"kind","match":{"value":"omniroute_memory"}}],
            "should":[{"key":"expiresAtUnix","range":{"lt":now}},{"key":"createdAtUnix","range":{"lt":now-self.days*86400}}]});
        let r = self
            .send(
                client,
                Method::POST,
                "count",
                Some(json!({"filter":filter,"exact":true})),
            )
            .await?
            .error_for_status()?;
        ensure!(r.status().is_success(), "Count failed");
        let n = r.json::<Value>().await.unwrap_or_default()["result"]["count"]
            .as_f64()
            .unwrap_or(0.)
            .round() as u64;
        if n > 0 {
            let r = self
                .send(
                    client,
                    Method::POST,
                    "delete",
                    Some(json!({"filter":filter})),
                )
                .await?;
            ensure!(r.status().is_success(), "Delete failed");
        }
        Ok(n)
    }
    pub(super) async fn cleanup(&self, client: &Client) -> Value {
        let result = self.purge(client).await;
        json!({"ok":result.is_ok(),"deletedCount":result.unwrap_or(0),"retentionDays":self.days})
    }
    async fn embed(&self, app: &App, input: &str) -> Result<Vec<Value>> {
        ensure!(
            self.model.contains('/'),
            "Invalid embedding model '{}'. Use provider/model format.",
            self.model
        );
        let req = Request::post("/v1/embeddings")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"model":self.model,"input":input}).to_string(),
            ))?;
        let response = proxy::forward(State(app.clone()), req).await;
        ensure!(
            response.status().is_success(),
            "Embeddings request failed ({})",
            response.status().as_u16()
        );
        let data: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4 * 1024 * 1024).await?)
                .unwrap_or_default();
        data["data"][0]["embedding"]
            .as_array()
            .filter(|v| !v.is_empty() && v.iter().all(Value::is_number))
            .cloned()
            .context("Embedding response missing vector")
    }
    async fn lookup(&self, app: &App, query: &str, limit: u64) -> Result<Vec<Value>> {
        ensure!(!self.host.is_empty(), "not_configured");
        let client = &app.client;
        let vector = self.embed(app, query).await?;
        let r = self.send(client, Method::GET, "", None).await?;
        if r.status() == StatusCode::NOT_FOUND {
            let mut spec = json!({"vectors":{"size":vector.len(),"distance":"Cosine"}});
            match self.quantization.as_str() {
                "int8" => {
                    spec["quantization_config"] =
                        json!({"scalar":{"type":"int8","always_ram":true,"quantile":0.99}})
                }
                "binary" => spec["quantization_config"] = json!({"binary":{"always_ram":true}}),
                _ => {}
            }
            let created = self.send(client, Method::PUT, "", Some(spec)).await?;
            if !created.status().is_success() {
                anyhow::bail!("{}", self.failure(created, 300).await);
            }
        } else if !r.status().is_success() {
            anyhow::bail!("{}", self.failure(r, 300).await);
        }
        let meta = self.metadata(client).await?.unwrap_or_default();
        let vector = if let Some(name) = meta["vectorName"].as_str() {
            json!({"name":name,"vector":vector})
        } else {
            json!(vector)
        };
        let mut body = json!({"vector":vector,"limit":limit,"filter":{"must":[{"key":"kind","match":{"value":"omniroute_memory"}}]},"with_payload":true});
        if self.quantization != "none" {
            body["params"] = json!({"quantization":{"rescore":true}});
        }
        let r = self
            .send(client, Method::POST, "search", Some(body))
            .await?;
        if !r.status().is_success() {
            anyhow::bail!("{}", self.failure(r, 300).await);
        }
        let data = r.json::<Value>().await.unwrap_or_default();
        Ok(data["result"].as_array().into_iter().flatten().map(|row|{
            let id=row["id"].as_str().map(String::from).unwrap_or_else(||row["id"].to_string());
            let mut result=json!({"id":id,"score":if row["score"].is_number(){row["score"].clone()}else{json!(0)}});
            if row["payload"].is_object() || row["payload"].is_array(){result["payload"]=row["payload"].clone();}
            result
        }).collect())
    }
    pub(super) async fn search(&self, app: &App, query: &str, limit: u64) -> Value {
        match self.lookup(app, query, limit).await {
            Ok(rows) => json!({"ok":true,"results":rows}),
            Err(e) => json!({"ok":false,"results":[],"error":e.to_string()}),
        }
    }
}
