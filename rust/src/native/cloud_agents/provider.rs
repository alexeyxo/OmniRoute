use super::*;
use Provider::*;
use anyhow::{Context, bail};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Provider {
    Jules,
    Devin,
    Codex,
    Cursor,
}
pub(super) const PROVIDERS: [Provider; 4] = [Jules, Devin, Codex, Cursor];
pub(super) struct Credential {
    pub key: String,
    pub url: Option<String>,
}

impl Provider {
    pub fn parse(id: &Value) -> Option<Self> {
        PROVIDERS.into_iter().find(|p| id == p.id())
    }
    pub fn id(self) -> &'static str {
        match self {
            Jules => "jules",
            Devin => "devin",
            Codex => "codex-cloud",
            Cursor => "cursor-cloud",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Jules => "Jules",
            Devin => "Devin",
            Codex => "Codex Cloud",
            Cursor => "Cursor Cloud",
        }
    }
    fn collection(self) -> &'static str {
        match self {
            Jules | Devin => "sessions",
            Codex => "codex/cloud/tasks",
            Cursor => "agents",
        }
    }
    fn item(self, id: &str) -> Result<String> {
        let id = if self == Jules {
            id.trim().strip_prefix("sessions/").unwrap_or(id.trim())
        } else {
            id
        };
        ensure!(!matches!(id, "" | "." | ".."), "Invalid task ID");
        let mut url = reqwest::Url::parse("https://example.invalid/")?;
        url.path_segments_mut().unwrap().push(id);
        Ok(format!("{}{}", self.collection(), url.path()))
    }

    async fn request(
        self,
        c: &Credential,
        path: &str,
        body: Option<Value>,
        operation: &str,
        read: bool,
    ) -> Result<Value> {
        let base = match self {
            Jules => "https://jules.googleapis.com/v1alpha",
            Devin => "https://api.devin.ai/v1",
            Codex => "https://api.openai.com/v1",
            Cursor => c
                .url
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("https://api.cursor.com/v0"),
        };
        let base = provider_http::endpoint(base).context("Invalid cloud agent URL")?;
        let remote = format!("{}/{path}", base.as_str().trim_end_matches('/'));
        let url = crate::endpoint(&remote)
            .parse::<reqwest::Url>()
            .context("Invalid cloud agent URL")?;
        tokio::time::timeout(Duration::from_secs(30), async {
            let client = provider_http::client(&url)
                .await
                .context("Connection failed")?;
            let request = if let Some(body) = body {
                client.post(url).json(&body)
            } else {
                client.get(url)
            };
            let request = if self == Jules {
                request.header("X-Goog-Api-Key", &c.key)
            } else {
                request.bearer_auth(&c.key)
            };
            let mut res = request.send().await.context("Connection failed")?;
            if !res.status().is_success() {
                let label = if self == Cursor {
                    "Cursor"
                } else {
                    self.name()
                };
                bail!("{label} {operation} failed: {}", res.status().as_u16());
            }
            if !read {
                return Ok(Value::Null);
            }
            let mut data = Vec::new();
            while let Some(chunk) = res.chunk().await.context("Cloud agent response failed")? {
                ensure!(
                    data.len() + chunk.len() <= 4 * 1024 * 1024,
                    "Cloud agent response too large"
                );
                data.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&data).context("Invalid cloud agent response")
        })
        .await
        .context("Connection timed out")?
    }
    pub async fn check(self, c: &Credential) -> Result<()> {
        let path = match self {
            Jules => "sources",
            Cursor => "repositories",
            Devin | Codex => return Ok(()),
        };
        self.request(c, path, None, "list sources", true).await?;
        Ok(())
    }
    pub async fn create(self, c: &Credential, v: &Value) -> Result<Value> {
        let id = generate("task");
        let source = &v["source"];
        let options = &v["options"];
        let repo = &source["repoUrl"];
        let branch = nonempty(&source["branch"]);
        let prompt = &v["prompt"];
        let mut body = match self {
            Jules => json!({"prompt":prompt,"title":source["repoName"],"sourceContext":{
                "source":github_source(repo.as_str().unwrap(),source["repoName"].as_str().unwrap()),
                "githubRepoContext":{"startingBranch":branch.unwrap_or("main")}}}),
            Devin => json!({"prompt":prompt,"repo_url":repo}),
            Codex => json!({"prompt":prompt,"repository_context":repo}),
            Cursor => json!({"prompt":{"text":prompt},"source":{"repository":repo}}),
        };
        if let Some(branch) = branch {
            match self {
                Cursor => body["source"]["ref"] = json!(branch),
                Codex | Devin => body["branch"] = json!(branch),
                Jules => {}
            }
        }
        if self == Jules && options["planApprovalRequired"] == true {
            body["requirePlanApproval"] = json!(true)
        }
        if self == Codex && options["environment"].is_object() {
            body["environment"] = json!({"setup":options["environment"]})
        }
        if options["autoCreatePr"] == true {
            match self {
                Cursor => body["autoCreatePr"] = json!(true),
                Jules => body["automationMode"] = json!("AUTO_CREATE_PR"),
                _ => {}
            }
        }
        let operation = if self == Cursor {
            "create agent"
        } else {
            "create task"
        };
        let data = self
            .request(c, self.collection(), Some(body), operation, true)
            .await?;
        let state = if self == Jules {
            "queued"
        } else {
            status::map(self, &data["status"])
        };
        let mut task = json!({"id":id,"providerId":self.id(),"status":state,"prompt":prompt,
            "source":source,"options":options,"createdAt":now()});
        if self == Jules {
            let name = nonempty(&data["name"]).unwrap_or_default().trim();
            task["externalId"] = json!(
                nonempty(&data["id"])
                    .or_else(|| Some(name.strip_prefix("sessions/").unwrap_or(name))
                        .filter(|s| !s.is_empty()))
                    .unwrap_or(&id)
            );
        } else if let Some(external) = data.get("id") {
            task["externalId"] = external.clone();
        }
        Ok(task)
    }
    pub async fn status(self, c: &Credential, id: &str) -> Result<Value> {
        let path = self.item(id)?;
        let state = self.request(c, &path, None, "get status", true);
        if self == Jules {
            let events = format!("{path}/activities?pageSize=30");
            let (session, activities) = tokio::join!(
                state,
                self.request(c, &events, None, "get activities", true)
            );
            return Ok(status::jules(
                &session?,
                &activities.unwrap_or_default()["activities"],
            ));
        }
        Ok(status::generic(self, &state.await?))
    }
    pub async fn send(self, c: &Credential, id: &str, message: Option<&str>) -> Result<Change> {
        let path = self.item(id)?;
        let Some(text) = message else {
            match self {
                Jules => {
                    self.request(
                        c,
                        &format!("{path}:approvePlan"),
                        Some(json!({})),
                        "approve plan",
                        false,
                    )
                    .await?;
                }
                Cursor => {
                    bail!("Cursor Cloud Agents run autonomously and do not support plan approval")
                }
                _ => bail!(
                    "{} does not support plan approval - it auto-plans",
                    self.name()
                ),
            }
            return Ok(Change::Status("running"));
        };
        let (suffix, body) = match self {
            Jules => (":sendMessage", json!({"prompt":text})),
            Devin => ("/message", json!({"content":text})),
            Codex => ("/followup", json!({"message":text})),
            Cursor => ("/followup", json!({"prompt":{"text":text}})),
        };
        self.request(
            c,
            &format!("{path}{suffix}"),
            Some(body),
            if self == Cursor {
                "follow-up"
            } else {
                "send message"
            },
            false,
        )
        .await?;
        Ok(Change::Message(
            json!({"id":generate("act"),"type":"message","content":text,"timestamp":now()}),
        ))
    }
}

fn github_source(raw: &str, name: &str) -> String {
    let url = reqwest::Url::parse(raw).unwrap();
    let mut parts = url.path().split('/').filter(|s| !s.is_empty());
    let (owner, repo) = match (parts.next(), parts.next()) {
        (Some(a), Some(b)) => (a, b),
        _ => {
            let mut parts = raw.rsplit('/').filter(|s| !s.is_empty());
            let repo = parts.next().unwrap_or(name);
            parts
                .next()
                .map(|owner| (owner, repo))
                .unwrap_or(("", name.trim()))
        }
    };
    let repo = if repo.to_ascii_lowercase().ends_with(".git") {
        &repo[..repo.len() - 4]
    } else {
        repo
    };
    format!("sources/github/{owner}/{repo}")
}
