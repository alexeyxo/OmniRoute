use super::*;
pub fn request(
    app: &App,
    name: &str,
    base: &str,
    token: String,
    body: &Value,
    limit: u64,
) -> reqwest::RequestBuilder {
    let country = body["country"].as_str().map(str::to_uppercase);
    let language = body["language"].as_str();
    let query = body["query"].as_str().unwrap().trim();
    let news = body["search_type"] == "news";
    let include = body["filters"]["include_domains"]
        .as_array()
        .filter(|v| !v.is_empty());
    let exclude = body["filters"]["exclude_domains"]
        .as_array()
        .filter(|v| !v.is_empty());
    match name {
        "x-search"=>app.client.post(base).bearer_auth(token).header("accept","application/json").json(&json!({"model":"grok-4.6","stream":false,"input":query,"tools":[{"type":"x_search"}]})),
        "xquik-search"=>app.client.get(base).header("x-api-key",token).header("accept","application/json").query(&[("q",query),("queryType","Latest"),("limit",&limit.to_string())]),
        "ollama-search" => app
            .client
            .post(base)
            .bearer_auth(token)
            .json(&json!({"query":query,"max_results":limit})),
        "serper-search" => {
            let mut data = json!({"q":query,"num":limit});
            if let Some(c) = country {
                data["gl"] = json!(c.to_lowercase())
            }
            if let Some(l) = language {
                data["hl"] = json!(l)
            }
            app.client
                .post(format!("{base}/{}", if news { "news" } else { "search" }))
                .header("X-API-Key", token)
                .json(&data)
        }
        "brave-search" => {
            let mut req = app
                .client
                .get(format!(
                    "{base}/{}/search",
                    if news { "news" } else { "web" }
                ))
                .header("X-Subscription-Token", token)
                .header("accept", "application/json")
                .query(&[("q", query), ("count", &limit.to_string())]);
            if let Some(c) = country {
                req = req.query(&[("country", c)])
            }
            if let Some(l) = language {
                req = req.query(&[("search_lang", l)])
            }
            req
        }
        "exa-search" => {
            let mut data = json!({"query":query,"numResults":limit,"type":"auto","text":true,"highlights":true});
            if let Some(v) = include {
                data["includeDomains"] = json!(v)
            }
            if let Some(v) = exclude {
                data["excludeDomains"] = json!(v)
            }
            if news {
                data["category"] = json!("news")
            }
            app.client.post(base).header("X-API-Key", token).json(&data)
        }
        _ => {
            let mut data = json!({"query":query,"max_results":limit});
            if let Some(c) = country {
                data["country"] = json!(c)
            }
            if name == "perplexity-search" {
                if let Some(l) = language {
                    data["search_language_filter"] = json!([l])
                }
                let mut domains = include.cloned().unwrap_or_default();
                domains.extend(
                    exclude
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(|d| json!(format!("-{d}"))),
                );
                if !domains.is_empty() {
                    data["search_domain_filter"] = json!(domains)
                }
            } else {
                data["topic"] = json!(if news { "news" } else { "general" });
                if let Some(v) = include {
                    data["include_domains"] = json!(v)
                }
                if let Some(v) = exclude {
                    data["exclude_domains"] = json!(v)
                }
            }
            app.client.post(base).bearer_auth(token).json(&data)
        }
    }
}
