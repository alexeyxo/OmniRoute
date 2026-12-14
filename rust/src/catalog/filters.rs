use super::*;
use axum::Extension;
use std::collections::HashSet;
type Params = Vec<(String, String)>;
const FLAGS: &[&str] = &[
    "attachment",
    "reasoning",
    "structured_output",
    "temperature",
    "thinking",
    "tool_calling",
    "vision",
];
const KINDS: &[&str] = &[
    "chat",
    "audio",
    "embedding",
    "image",
    "moderation",
    "music",
    "rerank",
    "video",
];
fn invalid(message: &str) -> Response {
    (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":message,"type":"invalid_request_error","code":"bad_request"}}))).into_response()
}
fn first<'a>(q: &'a Params, key: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}
fn list(v: &Value, field: &str) -> Result<Vec<String>, String> {
    if v.is_null() {
        return Ok(vec![]);
    }
    let raw = v
        .as_array()
        .map_or_else(|| std::slice::from_ref(v), Vec::as_slice);
    let mut out = vec![];
    for part in raw {
        let text = part
            .as_str()
            .ok_or_else(|| format!("Invalid value for {field}"))?;
        for name in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if field == "capabilities" && !FLAGS.contains(&name) {
                return Err(format!("Unknown capability. Valid: {}", FLAGS.join(", ")));
            }
            if name.encode_utf16().count() > 400 {
                return Err("Too big: expected string to have <=400 characters".into());
            }
            out.push(name.to_owned());
        }
    }
    let max = if field == "capabilities" { 200 } else { 1000 };
    if out.len() > max {
        return Err(format!("Too big: expected array to have <={max} items"));
    }
    Ok(out)
}
fn number(v: &Value, k: &str) -> Result<Option<u64>, String> {
    let n = &v[k];
    if n.is_null() {
        return Ok(None);
    }
    if let Some(x) = n.as_f64()
        && x.fract() == 0.
        && (0.0..=9_007_199_254_740_991.0).contains(&x)
        && (k != "limit" || x > 0.)
    {
        return Ok(Some(x as u64));
    }
    Err(if k == "limit" {
        "limit must be a positive integer".into()
    } else {
        format!("{k} must be a non-negative integer")
    })
}
fn text(v: &Value, k: &str) -> Result<Option<String>, String> {
    if v[k].is_null() {
        return Ok(None);
    }
    let s = v[k]
        .as_str()
        .ok_or_else(|| format!("Invalid value for {k}"))?
        .trim();
    match (k, s.encode_utf16().count()) {
        ("q", 0) => Err("q must not be empty".into()),
        (_, 0) => Err("Too small: expected string to have >=1 characters".into()),
        ("q", 201..) => Err("q must be at most 200 characters".into()),
        (_, 201..) => Err("Too big: expected string to have <=200 characters".into()),
        _ => Ok(Some(s.to_string())),
    }
}

struct Filters {
    flags: Vec<String>,
    context: u64,
    output: u64,
    kind: Option<String>,
    needle: Option<String>,
    owner: Option<String>,
    exclude: HashSet<String>,
    limit: usize,
}
impl Filters {
    fn parse(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or("Request body must be a JSON object")?;
        let flags = list(&v["capabilities"], "capabilities")?;
        let context = number(v, "min_context")?.unwrap_or(0);
        let output = number(v, "max_output")?.unwrap_or(0);
        let kind = v["kind"].as_str();
        if !v["kind"].is_null() && kind.is_none_or(|k| !KINDS.contains(&k)) {
            return Err(format!("Unknown kind. Valid: {}", KINDS.join(", ")));
        }
        let needle = text(v, "q")?.map(|s| s.to_lowercase());
        let owner = text(v, "owned_by")?;
        let exclude = list(&v["exclude"], "exclude")?.into_iter().collect();
        let limit = number(v, "limit")?.unwrap_or(20).min(100) as usize;
        let unknown = obj
            .keys()
            .filter(|k| {
                !matches!(
                    k.as_str(),
                    "capabilities"
                        | "min_context"
                        | "max_output"
                        | "kind"
                        | "q"
                        | "owned_by"
                        | "exclude"
                        | "limit"
                )
            })
            .cloned()
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            return Err(format!("Unknown field(s): {}", unknown.join(", ")));
        }
        Ok(Self {
            flags,
            context,
            output,
            kind: kind.map(String::from),
            needle,
            owner,
            exclude,
            limit,
        })
    }
    fn matches(&self, row: &Value) -> bool {
        let field = |k: &str| row[k].as_str().unwrap_or("");
        let kind = match field("type") {
            "" => "chat",
            t => t,
        };
        self.flags
            .iter()
            .all(|key| row["capabilities"][key] == true)
            && row["context_length"].as_u64().unwrap_or_default() >= self.context
            && row["max_output_tokens"].as_u64().unwrap_or_default() >= self.output
            && self.kind.as_deref().is_none_or(|k| k == kind)
            && self.needle.as_ref().is_none_or(|q| {
                field("id").to_lowercase().contains(q) || field("name").to_lowercase().contains(q)
            })
            && self.owner.as_deref().is_none_or(|p| p == field("owned_by"))
            && !self.exclude.contains(field("id"))
    }
}
async fn filtered(
    app: App,
    policy: Option<Extension<keys::Policy>>,
    f: &Filters,
) -> Result<Vec<Value>> {
    let s = app.current().await?;
    let mut rows = visible_models(&s, policy.as_deref());
    let combos_only = s
        .settings
        .get("exposeCombosOnly")
        .is_some_and(|x| x == true);
    rows.retain(|row| (!combos_only || row["owned_by"] == "combo") && f.matches(row));
    Ok(rows)
}

pub(crate) async fn shortlist(
    State(app): State<App>,
    policy: Option<Extension<keys::Policy>>,
    bytes: axum::body::Bytes,
) -> Response {
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return invalid("Request body must be valid JSON");
    };
    let f = match Filters::parse(&v) {
        Ok(f) => f,
        Err(msg) => return invalid(&msg),
    };
    let mut data = match filtered(app, policy, &f).await {
        Ok(rows) => rows,
        Err(e) => return internal(e),
    };
    data.sort_by(|a, b| {
        let compare = |k: &str| {
            a[k].as_str()
                .unwrap_or_default()
                .encode_utf16()
                .cmp(b[k].as_str().unwrap_or_default().encode_utf16())
        };
        compare("owned_by").then_with(|| compare("id"))
    });
    data.truncate(f.limit);
    Json(json!({"object":"list","data":data})).into_response()
}
pub(crate) async fn get_list(
    State(app): State<App>,
    policy: Option<Extension<keys::Policy>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<Params>,
) -> Response {
    if headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("claude-cli"))
    {
        crate::native::count_discovery(&app, None).await;
    }
    let mut v = json!({"capabilities":q.iter().filter(|(k,_)|k=="capability").map(|(_,v)|v).collect::<Vec<_>>(),"q":first(&q,"q"),"kind":first(&q,"kind")});
    if let Some(raw) = first(&q, "min_context") {
        v["min_context"] = raw
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|x| x.is_finite())
            .map_or(json!(false), |x| json!(x));
    }
    let f = match Filters::parse(&v) {
        Ok(f) => f,
        Err(msg) => return invalid(&msg),
    };
    // The parent grant is always applied first. A launch view can only narrow it.
    let view = if let Some(token) = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key")?.to_str().ok())
        .or_else(|| headers.get("x-goog-api-key")?.to_str().ok())
        .filter(|t| t.starts_with("olx_"))
    {
        let hash = keys::secret::fingerprint(token);
        match app.store.run(move|db|{
          let raw:Option<String>=db.query_row("SELECT view_json FROM launch_sessions WHERE secret_hash=? AND revoked_at IS NULL AND julianday(expires_at)>julianday('now')",[hash],|row|row.get(0))?;
          raw.map(|s|->Result<HashSet<String>>{
            let v:Value=serde_json::from_str(&s)?;
            Ok(serde_json::from_value(v["ids"].clone())?)
          }).transpose()
        }).await {Ok(v)=>v,Err(_)=>return error(StatusCode::UNAUTHORIZED,"Invalid launch session")}
    } else {
        None
    };
    let mut rows = match filtered(app, policy, &f).await {
        Ok(rows) => rows,
        Err(e) => return internal(e),
    };
    if let Some(allowed) = view {
        rows.retain(|r| r["id"].as_str().is_some_and(|id| allowed.contains(id)))
    }
    let after = first(&q, "after").map(str::trim).filter(|s| !s.is_empty());
    let limit = first(&q, "limit")
        .and_then(|s| {
            s.trim()
                .trim_start_matches('+')
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse::<usize>()
                .ok()
        })
        .filter(|n| *n > 0)
        .map(|n| n.min(10000));
    if let Some(i) = after.and_then(|after| rows.iter().position(|m| m["id"] == after)) {
        rows.drain(..=i);
    }
    let mut out = json!({"object":"list"});
    if after.is_some() || limit.is_some() {
        out["has_more"] = json!(limit.is_some_and(|n| rows.len() > n));
        if let Some(n) = limit {
            rows.truncate(n);
        }
        if let Some(last) = rows.last() {
            out["last_id"] = last["id"].clone();
        }
    }
    out["data"] = Value::Array(rows);
    Json(out).into_response()
}
