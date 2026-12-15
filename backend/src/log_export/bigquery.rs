use super::*;
use anyhow::{Context, bail};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ring::{rand::SystemRandom, signature};
use std::time::Duration;

const OAUTH: &str = "https://oauth2.googleapis.com/token";
const API: &str = "https://bigquery.googleapis.com/bigquery/v2";
const EVIDENCE: [&str; 2] = ["usage_evidence", "usage_estimated"];
const MAX_BYTES: usize = 9 * 1024 * 1024;

struct Schema {
    ttft: bool,
    evidence: bool,
    created: bool,
}
pub(super) struct Warehouse {
    client: reqwest::Client,
    cfg: Value,
    key: Value,
    dataset: String,
    table: String,
    token: Option<(String, i64)>,
    schema: Option<Schema>,
}
fn assertion(key: &Value, now: i64) -> Result<String> {
    let der = STANDARD
        .decode(
            key["private_key"]
                .as_str()
                .unwrap_or_default()
                .replace("\\n", "\n")
                .lines()
                .filter(|s| !s.starts_with("-----"))
                .map(str::trim)
                .collect::<String>(),
        )
        .context("Invalid service account private key")?;
    let pair = signature::RsaKeyPair::from_pkcs8(&der)
        .or_else(|_| signature::RsaKeyPair::from_der(&der))
        .map_err(|_| anyhow::anyhow!("Invalid service account private key"))?;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let payload=URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"iss":key["client_email"],"scope":"https://www.googleapis.com/auth/bigquery","aud":OAUTH,"iat":now,"exp":now+3600}))?);
    let data = format!("{header}.{payload}");
    let mut sig = vec![0; pair.public().modulus_len()];
    pair.sign(
        &signature::RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        data.as_bytes(),
        &mut sig,
    )
    .map_err(|_| anyhow::anyhow!("Service account signing failed"))?;
    Ok(format!("{data}.{}", URL_SAFE_NO_PAD.encode(sig)))
}
fn check(status: u16) -> Result<()> {
    ensure!(
        (200..300).contains(&status),
        "BigQuery request failed with HTTP {status}"
    );
    Ok(())
}
fn has(schema: &Value, name: &str) -> bool {
    schema["fields"]
        .as_array()
        .is_some_and(|a| a.iter().any(|f| f["name"] == name))
}
impl Warehouse {
    pub(super) fn new(cfg: Value) -> Result<Self> {
        let key: Value =
            serde_json::from_str(cfg["serviceAccountJson"].as_str().unwrap_or_default())
                .context("Service account key is not valid JSON")?;
        ensure!(key.is_object(), "Service account key must be a JSON object");
        if let Some(t) = key["type"].as_str().filter(|s| !s.is_empty()) {
            ensure!(t == "service_account", "Expected a service_account key")
        }
        for name in ["client_email", "private_key"] {
            ensure!(
                key[name].as_str().is_some_and(|s| !s.trim().is_empty()),
                "Service account key is missing {name}"
            )
        }
        ensure!(
            key["token_uri"].is_null() || key["token_uri"] == OAUTH,
            "Service account token_uri must be the Google OAuth token endpoint"
        );
        let mut url = reqwest::Url::parse(API)?;
        url.path_segments_mut().unwrap().extend([
            "projects",
            cfg["projectId"].as_str().context("Missing project")?,
            "datasets",
            cfg["datasetId"].as_str().context("Missing dataset")?,
        ]);
        let dataset = url.to_string();
        url.path_segments_mut()
            .unwrap()
            .extend(["tables", cfg["tableId"].as_str().context("Missing table")?]);
        Ok(Self {
            client: runner::client(30000)?,
            cfg,
            key,
            dataset,
            table: url.to_string(),
            token: None,
            schema: None,
        })
    }
    async fn authorize(&mut self) -> Result<()> {
        let now = Utc::now().timestamp();
        if self.token.as_ref().is_some_and(|(_, exp)| now + 60 < *exp) {
            return Ok(());
        }
        let jwt = assertion(&self.key, now)?;
        let r = self
            .client
            .post(OAUTH)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", &jwt),
            ])
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Google token exchange failed"))?;
        ensure!(
            r.status().is_success(),
            "Google token exchange failed: HTTP {}",
            r.status().as_u16()
        );
        let v: Value = serde_json::from_slice(&runner::bounded(r, 65536).await?)
            .context("Google token exchange failed")?;
        let token = v["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Google token exchange failed")?;
        self.token = Some((
            token.to_owned(),
            now + v["expires_in"].as_i64().unwrap_or(3600).clamp(0, 3600),
        ));
        Ok(())
    }
    async fn request(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<(u16, Value)> {
        let mut req = self
            .client
            .request(method, url)
            .bearer_auth(&self.token.as_ref().context("Missing access token")?.0);
        if let Some(v) = body {
            req = req.json(v)
        }
        if let Some(tag) = etag {
            req = req.header("if-match", tag)
        }
        let response = req
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("BigQuery network request failed"))?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Ok((status, Value::Null));
        }
        let v: Value = serde_json::from_slice(&runner::bounded(response, 2 * 1024 * 1024).await?)
            .context("Invalid BigQuery acknowledgement")?;
        ensure!(v.is_object(), "Invalid BigQuery acknowledgement");
        Ok((status, v))
    }
    pub(super) async fn probe(&mut self) -> Result<Value> {
        self.authorize().await?;
        let dataset = self.cfg["datasetId"].as_str().unwrap();
        let table = self.cfg["tableId"].as_str().unwrap();
        let email = self.key["client_email"].as_str().unwrap();
        for (kind, name, url) in [
            ("Dataset", dataset, &self.dataset),
            ("Table", table, &self.table),
        ] {
            let (code, _) = self.request(Method::GET, url, None, None).await?;
            if code == 404 {
                let auto = self.cfg["autoCreate"] == true;
                let suffix = if kind == "Dataset" {
                    "does not exist yet and "
                } else {
                    ""
                };
                let detail = if auto {
                    format!(
                        "Authenticated as {email}. {kind} {name} {suffix}will be created on the first export."
                    )
                } else {
                    format!("{kind} {name} not found and auto-create is off.")
                };
                return Ok(json!({"ok":auto,"detail":detail}));
            }
            check(code)?;
        }
        Ok(
            json!({"ok":true,"detail":format!("Authenticated as {email}. Table {dataset}.{table} is reachable.")}),
        )
    }
    async fn existing(&self, v: Value) -> Result<Schema> {
        let mut schema = v["schema"].clone();
        let ttft = has(&schema, "ttft_ms");
        if self.cfg["autoCreate"] == true
            && let Some(tag) = v["etag"].as_str().filter(|s| !s.is_empty())
            && schema["fields"].is_array()
        {
            let missing = SPEC["bigQueryTable"]["fields"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| {
                    let name = f["name"].as_str().unwrap();
                    EVIDENCE.contains(&name) && !has(&schema, name)
                })
                .cloned()
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                schema["fields"].as_array_mut().unwrap().extend(missing);
                let (code, response) = self
                    .request(
                        Method::PATCH,
                        &self.table,
                        Some(&json!({"schema":schema})),
                        Some(tag),
                    )
                    .await?;
                check(code)?;
                schema = response["schema"].clone();
            }
        }
        Ok(Schema {
            ttft,
            evidence: EVIDENCE.iter().all(|k| has(&schema, k)),
            created: false,
        })
    }
    async fn prepare(&self) -> Result<Schema> {
        let (code, v) = self.request(Method::GET, &self.table, None, None).await?;
        if code != 404 {
            check(code)?;
            return self.existing(v).await;
        }
        let cfg = &self.cfg;
        ensure!(
            cfg["autoCreate"] == true,
            "Table {}.{} does not exist and auto-create is off",
            cfg["datasetId"].as_str().unwrap(),
            cfg["tableId"].as_str().unwrap()
        );
        let (code, _) = self.request(Method::GET, &self.dataset, None, None).await?;
        if code == 404 {
            let body = json!({"datasetReference":{"projectId":cfg["projectId"],"datasetId":cfg["datasetId"]},"location":cfg["location"]});
            let (code, _) = self
                .request(
                    Method::POST,
                    self.dataset.rsplit_once('/').unwrap().0,
                    Some(&body),
                    None,
                )
                .await?;
            if code != 409 {
                check(code)?;
            }
        } else {
            check(code)?
        }
        let mut partition = json!({"type":"DAY","field":"timestamp"});
        if let Some(n) = cfg["partitionExpirationDays"].as_u64().filter(|n| *n > 0) {
            partition["expirationMs"] = json!((n * 86400000).to_string());
        }
        let body = json!({"tableReference":{"projectId":cfg["projectId"],"datasetId":cfg["datasetId"],"tableId":cfg["tableId"]},
      "schema":SPEC["bigQueryTable"],"timePartitioning":partition,"clustering":{"fields":SPEC["clustering"]}});
        let (code, _) = self
            .request(
                Method::POST,
                &format!("{}/tables", self.dataset),
                Some(&body),
                None,
            )
            .await?;
        if code == 409 {
            let (code, v) = self.request(Method::GET, &self.table, None, None).await?;
            check(code)?;
            return self.existing(v).await;
        }
        check(code)?;
        Ok(Schema {
            ttft: true,
            evidence: true,
            created: true,
        })
    }
    async fn insert(&self, rows: &[Value], created: bool) -> Result<()> {
        let body = payload(rows);
        let url = format!("{}/insertAll", self.table);
        for attempt in 1..=7 {
            let (code, v) = self.request(Method::POST, &url, Some(&body), None).await?;
            let delay = match code {
                404 if created && attempt <= 6 => 2000,
                408 | 429 | 500 | 502 | 503 | 504 if attempt < 3 => 500 << (attempt - 1),
                _ => {
                    check(code)?;
                    if let Some(errors) = v.get("insertErrors") {
                        let n = errors
                            .as_array()
                            .context("Invalid BigQuery acknowledgement")?
                            .len();
                        ensure!(n == 0, "BigQuery rejected {n} of {} rows", rows.len());
                    }
                    return Ok(());
                }
            };
            tokio::time::sleep(Duration::from_millis(delay)).await
        }
        bail!("BigQuery retry limit reached")
    }
    pub(super) async fn send(&mut self, records: &[Value]) -> Result<()> {
        self.authorize().await?;
        if self.schema.is_none() {
            self.schema = Some(self.prepare().await?)
        }
        let schema = self.schema.as_ref().unwrap();
        ensure!(
            schema.evidence
                || records
                    .iter()
                    .all(|r| r["usage_evidence"].is_null() && r["usage_estimated"] != true),
            "BigQuery table needs nullable usage_evidence STRING and usage_estimated BOOL columns before exporting metering evidence"
        );
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let base = payload(&[]).to_string().len();
        let mut size = base;
        let mut rows = vec![];
        for item in records {
            let mut row = item.as_object().unwrap().clone();
            row.remove("rowId");
            if !schema.ttft {
                row.remove("ttft_ms");
            }
            if !schema.evidence {
                for k in EVIDENCE {
                    row.remove(k);
                }
            }
            row.insert("exported_at".into(), json!(timestamp));
            let v = json!({"insertId":item["id"],"json":row});
            let bytes = v.to_string().len();
            ensure!(
                base + bytes <= MAX_BYTES,
                "BigQuery row exceeds the request size limit"
            );
            if rows.len() >= 500 || size + bytes + 1 > MAX_BYTES && !rows.is_empty() {
                self.insert(&rows, schema.created).await?;
                rows.clear();
                size = base;
            }
            size += bytes + usize::from(!rows.is_empty());
            rows.push(v);
        }
        if !rows.is_empty() {
            self.insert(&rows, schema.created).await?
        }
        Ok(())
    }
}
fn payload(rows: &[Value]) -> Value {
    json!({"kind":"bigquery#tableDataInsertAllRequest","skipInvalidRows":false,"ignoreUnknownValues":false,"rows":rows})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixture(base: &str) -> Result<Warehouse> {
        let mut w = Warehouse::new(json!({
          "projectId":"project","datasetId":"logs","tableId":"calls","location":"EU",
          "autoCreate":true,"partitionExpirationDays":14,
          "serviceAccountJson":json!({"client_email":"fixture@example.invalid","private_key":"fake"}).to_string()
        }))?;
        w.dataset = format!("{base}/datasets/logs");
        w.table = format!("{}/tables/calls", w.dataset);
        w.token = Some(("fixture".to_owned(), i64::MAX));
        Ok(w)
    }
    #[tokio::test]
    async fn create_partitioned_table_retry_and_reject_partial_inserts() -> Result<()> {
        let attempts = Arc::new(AtomicUsize::new(0));
        let seen = attempts.clone();
        let mock=Router::new()
      .route("/datasets/logs",get(||async{StatusCode::NOT_FOUND}))
      .route("/datasets",post(|Json(v):Json<Value>|async move{
         assert_eq!(v["datasetReference"]["datasetId"],"logs");
         assert_eq!(v["location"],"EU");
         StatusCode::CONFLICT
      }))
      .route("/datasets/logs/tables/calls",get(||async{StatusCode::NOT_FOUND}))
      .route("/datasets/logs/tables",post(|Json(v):Json<Value>|async move{
         assert_eq!(v["timePartitioning"]["expirationMs"],"1209600000");
         assert!(has(&v["schema"],"ttft_ms")&&has(&v["schema"],"usage_estimated"));
         assert_eq!(v["clustering"]["fields"],SPEC["clustering"]);
         Json(json!({}))
      }))
      .route("/datasets/logs/tables/calls/insertAll",post(move|headers:HeaderMap,Json(v):Json<Value>|async move{
         assert_eq!(headers["authorization"],"Bearer fixture");
         assert_eq!(v["skipInvalidRows"],false);
         let first=&v["rows"][0];
         assert_eq!(first["insertId"],first["json"]["id"]);
         assert!(first["json"].get("rowId").is_none());
         assert!(first["json"]["exported_at"].is_string());
         match seen.fetch_add(1,Ordering::SeqCst){
           0=>(StatusCode::SERVICE_UNAVAILABLE,Json(json!({}))),
           1=>{assert_eq!(v["rows"].as_array().unwrap().len(),500);(StatusCode::OK,Json(json!({})))},
           _=>{assert_eq!(first["insertId"],"log-500");(StatusCode::OK,Json(json!({"insertErrors":[{"index":0,"errors":[{"message":"untrusted-error"}]}]})))}
         }
      }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut w = fixture(&format!("http://{}", listener.local_addr()?))?;
        let task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        assert_eq!(w.probe().await?["ok"], true);
        let records=(0..501).map(|i|json!({"rowId":i+1,"id":format!("log-{i}"),"ttft_ms":100,"usage_estimated":true})).collect::<Vec<_>>();
        assert_eq!(
            w.send(&records).await.unwrap_err().to_string(),
            "BigQuery rejected 1 of 1 rows"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        task.abort();
        Ok(())
    }
    #[tokio::test]
    async fn additive_schema_repair_must_be_confirmed() -> Result<()> {
        let mock=Router::new().route("/datasets/logs/tables/calls",get(||async{
       Json(json!({"etag":"revision","schema":{"fields":[{"name":"id"},{"name":"usage_evidence"}]}}))
    }).patch(|h:HeaderMap,Json(v):Json<Value>|async move{
       assert_eq!(h["if-match"],"revision");
       assert!(has(&v["schema"],"id"));
       assert_eq!(v["schema"]["fields"].as_array().unwrap().len(),3);
       assert!(has(&v["schema"],"usage_estimated"));
       Json(json!({"schema":{"fields":[{"name":"id"}]}}))
    }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut w = fixture(&format!("http://{}", listener.local_addr()?))?;
        let task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        assert!(
            w.send(&[json!({"id":"record","usage_estimated":true})])
                .await
                .unwrap_err()
                .to_string()
                .contains("nullable usage_evidence")
        );
        task.abort();
        Ok(())
    }
}
