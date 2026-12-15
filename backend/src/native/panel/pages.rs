use super::*;
struct Doc {
    url: &'static str,
    title: &'static str,
    headings: &'static [&'static str],
    breadcrumbs: &'static [&'static str],
}
const DOCS: &[Doc] = include!(concat!(env!("OUT_DIR"), "/docs.rs"));
pub(super) async fn search(Query(q): Query<Params>) -> Response {
    let term = q
        .get("query")
        .map_or("", String::as_str)
        .trim()
        .to_lowercase();
    if term.is_empty() || term.len() > 256 {
        return Json(json!([])).into_response();
    }
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .min(100);
    let tokens = term.split_whitespace().collect::<Vec<_>>();
    let mut results = vec![];
    for page in DOCS {
        let name = page.title.to_lowercase();
        let heading = page
            .headings
            .iter()
            .filter_map(|&h| {
                let lower = h.to_lowercase();
                if lower == term {
                    Some((0, h))
                } else if lower.contains(&term) {
                    Some((2, h))
                } else if tokens.iter().all(|t| lower.contains(t)) {
                    Some((4, h))
                } else {
                    None
                }
            })
            .min_by_key(|(rank, _)| *rank);
        let title_rank = if name == term {
            1
        } else if name.contains(&term) {
            3
        } else if tokens.iter().all(|t| name.contains(t)) {
            5
        } else {
            6
        };
        let rank = heading.map_or(title_rank, |(r, _)| r.min(title_rank));
        if rank < 6 {
            results.push((rank, page, heading));
        }
    }
    results.sort_by_key(|(rank, page, _)| (*rank, page.url));
    let mut rows = vec![];
    for (_, page, heading) in results {
        if rows.len() >= limit {
            break;
        }
        let url = page.url;
        rows.push(json!({"type":"page","id":url,"url":url,"content":page.title,"breadcrumbs":page.breadcrumbs}));
        if let Some((_, h)) = heading
            && rows.len() < limit
        {
            let slug = h
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
                .collect::<String>()
                .replace(' ', "-");
            let text = h
                .split_whitespace()
                .map(|word| {
                    let escaped = escape(word);
                    if tokens.contains(&word.to_lowercase().as_str()) {
                        format!("<mark>{escaped}</mark>")
                    } else {
                        escaped
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            rows.push(json!({"type":"heading","id":format!("{url}-1"),"url":format!("{url}#{slug}"),"content":text}));
        }
    }
    Json(rows).into_response()
}
fn origin(raw: &str, referer: bool) -> Option<String> {
    if raw.contains(['*', '\\']) || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let url = reqwest::Url::parse(raw).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || (!referer && (url.path() != "/" || url.query().is_some() || url.fragment().is_some()))
    {
        return None;
    }
    if url.scheme() != "https"
        && !(url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}
fn ancestor(h: &HeaderMap) -> Option<String> {
    let mut allowed = BTreeSet::new();
    for part in env::var("QUOTA_WIDGET_EMBED_ORIGINS").ok()?.split(',') {
        if !allowed.insert(origin(part.trim(), false)?) {
            return None;
        }
    }
    let mut matched = None;
    for k in [header::ORIGIN, header::REFERER] {
        for raw in h.get_all(&k) {
            let candidate = origin(raw.to_str().ok()?, k == header::REFERER)?;
            if !allowed.contains(&candidate) || matched.as_ref().is_some_and(|s| s != &candidate) {
                return None;
            }
            matched = Some(candidate);
        }
    }
    matched
}
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn accounts(db: &Connection) -> Result<String> {
    let cache = quota::availability::cached(db, chrono::Utc::now().timestamp_millis())?;
    let mut items = String::new();
    for row in rows(
        db,
        "SELECT id,provider,coalesce(nullif(name,''),nullif(display_name,''),provider) label FROM provider_connections WHERE is_active=1 AND auth_type IN ('oauth','apikey') ORDER BY priority",
        [],
    )? {
        let provider = row["provider"].as_str().unwrap_or_default();
        if !CATALOG["quotaProviders"]
            .as_array()
            .is_some_and(|a| a.contains(&row["provider"]))
        {
            continue;
        }
        let label = row["label"].as_str().unwrap_or(provider);
        let label = if let Some((user, domain)) = label.rsplit_once('@') {
            format!(
                "{}***@***{}",
                user.chars().take(3).collect::<String>(),
                domain
                    .chars()
                    .skip(domain.chars().count().saturating_sub(3))
                    .collect::<String>()
            )
        } else {
            label.to_owned()
        };
        let mut lines = vec![];
        if let Some(windows) = cache
            .get(row["id"].as_str().unwrap())
            .and_then(|c| c["quotas"].as_object())
        {
            for (key, w) in windows.iter().take(8) {
                let name = escape(w["displayName"].as_str().unwrap_or(key));
                if w["unlimited"] == true {
                    lines.push(format!("{name} Unlimited"))
                } else if let Some(n) = quota::availability::remaining(w) {
                    lines.push(format!("{name} {:.0}%", n.round()))
                }
            }
        }
        let quotas = if lines.is_empty() {
            String::new()
        } else {
            format!(": {}", lines.join(", "))
        };
        items.push_str(&format!(
            "<li>{} ({}){quotas}</li>",
            escape(&label),
            escape(provider)
        ))
    }
    Ok(if items.is_empty() {
        "<p>No Providers Connected</p>".into()
    } else {
        format!("<ul>{items}</ul>")
    })
}
pub(super) async fn widget(State(app): State<App>, h: HeaderMap) -> Response {
    let allowed = ancestor(&h).filter(|_| auth::valid(&app, &h));
    let (status, mode, body, frame) = if let Some(a) = allowed {
        match app.store.run(accounts).await {
            Ok(b) => (200, "session", b, a),
            Err(_) => (500, "blocked", String::new(), "'none'".into()),
        }
    } else {
        (
            403,
            "blocked",
            "<p>Authentication required - sign in to the dashboard</p>".into(),
            "'none'".into(),
        )
    };
    let html = format!(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>Provider Quota</title><style>body{{font:14px/1.4 system-ui,sans-serif;margin:16px;color:#111}}h1{{font-size:16px;margin:0 0 12px}}li{{margin:4px 0}}</style></head><body data-omniroute-quota-widget="{mode}"><h1>Provider Quota</h1>{body}</body></html>"#
    );
    (
        StatusCode::from_u16(status).unwrap(),
        [
            ("content-type", "text/html; charset=utf-8".to_string()),
            ("cache-control", "private, no-store".into()),
            ("x-content-type-options", "nosniff".into()),
            (
                "content-security-policy",
                format!("default-src 'none'; style-src 'unsafe-inline'; frame-ancestors {frame}"),
            ),
        ],
        html,
    )
        .into_response()
}
