use super::*;
use anyhow::{anyhow, ensure};
use std::time::Duration;

const PRIMARY: &str = "https://api.wulong.dev/arena-ai-leaderboards/v1/leaderboard";
const FALLBACK: &str = "https://datasets-server.huggingface.co/filter";

#[derive(serde::Deserialize)]
pub(super) struct Model {
    pub model: String,
    pub score: f64,
    #[serde(default)]
    pub votes: f64,
}
pub(super) struct Boards {
    pub boards: Vec<(&'static str, Vec<Model>)>,
    pub date: Option<String>,
    pub source: &'static str,
}
async fn fetch(
    app: &App,
    url: &str,
    params: &[(&str, &str)],
    category: &str,
    hf: bool,
) -> Result<Vec<u8>> {
    for attempt in 1..=3 {
        let response = app
            .client
            .get(url)
            .query(params)
            .timeout(Duration::from_secs(30))
            .send()
            .await;
        if hf
            && attempt < 3
            && !response
                .as_ref()
                .is_ok_and(|r| !r.status().is_server_error())
        {
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
            continue;
        }
        let mut response = response.map_err(|_| anyhow!("fetch failed"))?;
        let status = response.status();
        if !status.is_success() {
            if hf {
                return Err(anyhow!(
                    "HF datasets-server \"{category}\" [{}]",
                    status.as_u16()
                ));
            }
            return Err(anyhow!(
                "Arena API fetch failed for \"{category}\" [{}]: {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or_default()
            ));
        }
        let mut buffer = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("fetch failed"))?
        {
            ensure!(
                buffer.len() + chunk.len() <= 16 * 1024 * 1024,
                "Arena response too large"
            );
            buffer.extend_from_slice(&chunk);
        }
        return Ok(buffer);
    }
    unreachable!()
}
async fn primary(app: &App, name: &str) -> Result<Vec<Model>> {
    let url = env::var("OMNIROUTE_ARENA_URL").unwrap_or_else(|_| PRIMARY.into());
    let data = fetch(app, &url, &[("name", name)], name, false).await?;
    #[derive(serde::Deserialize)]
    struct Board {
        #[serde(default)]
        models: Vec<Model>,
    }
    Ok(serde_json::from_slice::<Board>(&data)
        .map_err(|_| anyhow!("Arena API returned invalid JSON for \"{name}\""))?
        .models)
}
fn slug(name: &str) -> String {
    let mut name = name.trim().to_lowercase();
    if let Some((prefix, tag)) = name.strip_suffix(')').and_then(|s| s.rsplit_once('(')) {
        name = match tag.trim() {
            level @ ("high" | "low" | "medium" | "xhigh" | "max" | "thinking") => {
                format!("{}-{level}", prefix.trim_end())
            }
            _ => prefix.into(),
        }
    }
    name.split_whitespace().collect::<Vec<_>>().join("-")
}
#[derive(serde::Deserialize)]
struct Page {
    num_rows_total: usize,
    rows: Vec<Wrapper>,
}
#[derive(serde::Deserialize)]
struct Wrapper {
    row: Entry,
}
#[derive(serde::Deserialize)]
struct Entry {
    model_name: String,
    rating: f64,
    vote_count: Option<f64>,
    leaderboard_publish_date: Option<String>,
}
async fn fallback(app: &App, name: &str) -> Result<(Vec<Model>, Option<String>)> {
    let url = env::var("OMNIROUTE_ARENA_HF_URL").unwrap_or_else(|_| FALLBACK.into());
    let mut models = vec![];
    let mut date = None;
    for i in 0..10 {
        let params = [
            ("dataset", "lmarena-ai/leaderboard-dataset"),
            ("config", "text"),
            ("split", "latest"),
            ("where", &format!("\"category\"='{name}'")),
            ("offset", &(i * 100).to_string()),
            ("length", "100"),
        ];
        let data = fetch(app, &url, &params, name, true).await?;
        let page: Page = serde_json::from_slice(&data)?;
        if page.rows.is_empty() {
            break;
        }
        for Wrapper { row } in page.rows {
            ensure!(!row.model_name.is_empty(), "Empty Arena model name");
            date = date.or(row.leaderboard_publish_date);
            models.push(Model {
                model: slug(&row.model_name),
                score: row.rating,
                votes: row.vote_count.unwrap_or_default(),
            });
        }
        if models.len() >= page.num_rows_total {
            break;
        }
    }
    ensure!(
        !models.is_empty(),
        "HF dataset returned no rows for \"{name}\""
    );
    Ok((models, date))
}

pub(super) async fn load(app: &App) -> Result<Boards> {
    let mut boards = Boards {
        boards: vec![],
        source: "wulong",
        date: None,
    };
    let mut errors = vec![];
    let (text, code) = tokio::join!(primary(app, "text"), primary(app, "code"));
    for (k, result) in [("text", text), ("code", code)] {
        match result {
            Ok(models) => boards.boards.push((k, models)),
            Err(e) => errors.push(e.to_string()),
        }
    }
    if boards.boards.iter().any(|(_, m)| !m.is_empty()) {
        return Ok(boards);
    }
    let mut failures = vec![];
    let (text, code) = tokio::join!(fallback(app, "overall"), fallback(app, "coding"));
    for (k, result) in [("text", text), ("code", code)] {
        match result {
            Ok((models, date)) => {
                boards.date = boards.date.or(date);
                boards.source = "huggingface";
                boards.boards.push((k, models));
            }
            Err(e) => failures.push(e.to_string()),
        }
    }
    ensure!(
        !boards.boards.is_empty(),
        "All Arena leaderboard fetches failed: {} | Hugging Face fallback failed: {}",
        errors.join("; "),
        failures.join("; ")
    );
    Ok(boards)
}
