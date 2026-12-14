use super::*;
use std::collections::HashSet;
fn links(v: &Value, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    match v {
        Value::Array(list) => {
            for item in list {
                links(item, out, seen)
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                links(item, out, seen)
            }
        }
        Value::String(s) => {
            for word in s.split([' ', '\n', '\t', '(', ')', '[', ']', '<', '>', '"']) {
                let candidate = word.trim_end_matches(['.', ',', ';']);
                if candidate.starts_with("https://")
                    && candidate.len() <= 4096
                    && seen.insert(candidate.into())
                {
                    out.push(candidate.into())
                }
            }
        }
        _ => {}
    }
}
pub(super) fn hits(v: &Value, provider: &str, query: &str) -> Value {
    if provider == "xquik-search" {
        let tweets=v["tweets"].as_array().into_iter().flatten().filter_map(|row|{
            let id=row["id"].as_str().filter(|s|!s.is_empty()&&s.bytes().all(|b|b.is_ascii_digit()))?;
            let user=row["author"]["username"].as_str().filter(|s|!s.is_empty()&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_'));
            let url=format!("https://x.com/{}/status/{id}",user.unwrap_or("i"));
            Some(json!({"title":user.map_or("X post".into(),|s|format!("@{s}")),"url":url,"snippet":row["text"].as_str()?,"author":user,"publishedDate":row["createdAt"]}))
        }).collect::<Vec<_>>();
        return json!({"results":tweets});
    }
    let mut urls = vec![];
    let mut seen = HashSet::new();
    for k in ["citations", "output", "output_text"] {
        links(&v[k], &mut urls, &mut seen)
    }
    let content = v["output_text"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            v["output"].as_array()?.iter().find_map(|item| {
                item["text"].as_str().or_else(|| {
                    item["content"]
                        .as_array()?
                        .iter()
                        .find_map(|part| part["text"].as_str())
                })
            })
        })
        .unwrap_or(query)
        .trim()
        .chars()
        .take(500)
        .collect::<String>();
    let mut posts = vec![];
    let mut others = vec![];
    for link in urls {
        let Ok(url) = reqwest::Url::parse(&link) else {
            continue;
        };
        let social = matches!(
            url.host_str(),
            Some("x.com" | "twitter.com" | "www.x.com" | "www.twitter.com")
        );
        let author = url.path_segments().and_then(|mut p| p.next()).filter(|s| {
            social && !s.is_empty() && !matches!(*s, "i" | "intent" | "share" | "search")
        });
        let row = json!({"url":link,"title":author.map_or("X post".into(),|s|format!("@{s}")),"snippet":content,"author":author});
        if social {
            posts.push(row)
        } else {
            others.push(row)
        }
    }
    json!({"results":if posts.is_empty(){others}else{posts}})
}
