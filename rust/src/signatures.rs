// Learn tag names only, never user text or raw session identifiers. Like the
// original gateway, expose counters without rewriting the provider's content.
use super::*;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    sync::LazyLock,
};
const DEFAULTS: [&str; 6] = [
    "<antThinking>",
    "</antThinking>",
    "<thinking>",
    "</thinking>",
    "<internal_thought>",
    "</internal_thought>",
];
static TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"</?[a-zA-Z_][a-zA-Z0-9_]{0,96}(?:Thinking|thinking|thought|Thought|internal_thought)>",
    )
    .unwrap()
});
static VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(-[0-9]{4}-[0-9]{2}-[0-9]{2}|-[0-9]{8,}|-[0-9]+(\.[0-9]+)*)$").unwrap()
});
type Key = [u8; 32];
#[derive(Default)]
struct Layer(VecDeque<(Key, HashSet<String>)>);
impl Layer {
    fn add(&mut self, key: Key, tag: &str) {
        let pos = self.0.iter().position(|e| e.0 == key).unwrap_or_else(|| {
            if self.0.len() >= 500 {
                self.0.pop_front();
            }
            self.0.push_back((key, HashSet::new()));
            self.0.len() - 1
        });
        let patterns = &mut self.0[pos].1;
        if patterns.len() < 50 {
            patterns.insert(tag.to_owned());
        }
    }
    fn stats(&self) -> Value {
        json!({"entries":self.0.len(),"patterns":self.0.iter().map(|v|v.1.len()).sum::<usize>()})
    }
}
#[derive(Default)]
pub struct Patterns(std::sync::Mutex<[Layer; 3]>);
impl Patterns {
    pub fn stats(&self) -> Value {
        let layers = self.0.lock().unwrap();
        json!({"tool":layers[0].stats(),"family":layers[1].stats(),"session":layers[2].stats(),"defaultCount":DEFAULTS.len()})
    }
}
pub struct Context {
    patterns: Arc<Patterns>,
    keys: [Option<Key>; 3],
}
impl Context {
    pub fn new(patterns: Arc<Patterns>, headers: &axum::http::HeaderMap) -> Self {
        let hash = |key: &str| {
            headers
                .get(key)
                .filter(|h| !h.is_empty())
                .map(|h| Sha256::digest(h.as_bytes()).into())
        };
        Self {
            patterns,
            keys: [
                hash("x-client-name").or_else(|| hash("user-agent")),
                None,
                hash("x-session-id").or_else(|| hash("x-omniroute-session-id")),
            ],
        }
    }
    pub fn model(&mut self, name: &str) {
        let family = VERSION.replace(name.split('@').next().unwrap_or(name), "");
        self.keys[1] = Some(Sha256::digest(family.as_bytes()).into());
    }
    pub fn observe(&self, v: &Value) {
        for text in v["choices"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|c| [&c["delta"]["content"], &c["message"]["content"]])
            .chain([&v["delta"]["text"]])
            .chain(
                v["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|b| &b["text"]),
            )
            .filter_map(Value::as_str)
            .filter(|s| s.contains('<'))
        {
            for tag in TAGS
                .find_iter(text)
                .map(|m| m.as_str())
                .filter(|t| !DEFAULTS.contains(t))
                .take(50)
            {
                let mut layers = self.patterns.0.lock().unwrap();
                for (layer, key) in layers.iter_mut().zip(self.keys) {
                    if let Some(k) = key {
                        layer.add(k, tag);
                    }
                }
            }
        }
    }
}
#[test]
fn learns_distinct_tags_per_context() {
    let store = Arc::new(Patterns::default());
    let mut h = axum::http::HeaderMap::new();
    h.insert("x-session-id", "private".parse().unwrap());
    let mut c = Context::new(store.clone(), &h);
    for model in ["example-2025-01-01", "example-2025-02-02"] {
        c.model(model);
        c.observe(
            &json!({"choices":[{"delta":{"content":"<thinking><xThought>testing</xThought>"}}]}),
        );
    }
    assert_eq!(store.stats()["family"], json!({"entries":1,"patterns":2}));
    assert_eq!(store.stats()["session"]["patterns"], 2);
    assert_eq!(store.stats()["tool"]["patterns"], 0);
}
