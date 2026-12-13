use super::*;

pub(super) enum Schema {
    Task,
    Action,
    Credential,
}
use Schema::*;

#[derive(Default)]
struct Issues(Vec<Value>);
impl Issues {
    fn check(&mut self, input: Option<&Value>, path: &[&str], kind: &str) -> bool {
        let actual = match input {
            None => "undefined",
            Some(Value::Null) => "null",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Number(_)) => "number",
            Some(Value::String(_)) => "string",
            Some(Value::Array(_)) => "array",
            Some(Value::Object(_)) => "object",
        };
        if actual == kind {
            return true;
        }
        self.0
            .push(json!({"code":"invalid_type","expected":kind,"path":path,
            "message":format!("Invalid input: expected {kind}, received {actual}")}));
        false
    }
    fn text(&mut self, input: Option<&Value>, path: &[&str], url: bool) {
        if !self.check(input, path, "string") {
            return;
        }
        let value = input.unwrap().as_str().unwrap();
        if url {
            if reqwest::Url::parse(value.trim()).is_err() {
                self.0.push(json!({"code":"invalid_format","format":"url","path":path,"message":"Invalid URL"}));
            }
        } else if value.is_empty() {
            self.0.push(
                json!({"origin":"string","code":"too_small","minimum":1,"inclusive":true,
                "path":path,"message":"Too small: expected string to have >=1 characters"}),
            );
        } else if path == ["prompt"] && value.chars().count() > 10000 {
            self.0.push(
                json!({"origin":"string","code":"too_big","maximum":10000,"inclusive":true,
                "path":path,"message":"Too big: expected string to have <=10000 characters"}),
            );
        }
    }
    fn task(&mut self, v: &mut Value) {
        self.text(v.get("prompt"), &["prompt"], false);
        if self.check(v.get("source"), &["source"], "object") {
            let s = &mut v["source"];
            s.as_object_mut()
                .unwrap()
                .retain(|k, _| matches!(k.as_str(), "repoName" | "repoUrl" | "branch"));
            self.text(s.get("repoName"), &["source", "repoName"], false);
            self.text(s.get("repoUrl"), &["source", "repoUrl"], true);
            if let Some(branch) = s.get("branch") {
                self.check(Some(branch), &["source", "branch"], "string");
            }
        }
        if v.get("options").is_none() {
            v["options"] = json!({});
        }
        if self.check(v.get("options"), &["options"], "object") {
            let opts = &mut v["options"];
            opts.as_object_mut().unwrap().retain(|k, _| {
                matches!(
                    k.as_str(),
                    "autoCreatePr" | "planApprovalRequired" | "environment"
                )
            });
            for k in ["autoCreatePr", "planApprovalRequired"] {
                if let Some(b) = opts.get(k) {
                    self.check(Some(b), &["options", k], "boolean");
                }
            }
            if let Some(env) = opts.get_mut("environment")
                && self.check(Some(env), &["options", "environment"], "object")
            {
                let vars = env.as_object_mut().unwrap();
                vars.remove("__proto__");
                for (key, value) in vars.iter() {
                    self.check(Some(value), &["options", "environment", key], "string");
                }
            }
        }
    }
}

pub(super) fn parse(raw: &[u8], schema: Schema) -> Result<Value, Box<Response>> {
    let input = serde_json::from_slice::<Value>(raw).ok();
    let mut errors = Issues::default();
    let valid = errors.check(input.as_ref(), &[], "object");
    let mut v = input.unwrap_or_default();
    if valid {
        if !matches!(schema, Action) && Provider::parse(&v["providerId"]).is_none() {
            errors.0.push(json!({"code":"invalid_value","values":PROVIDERS.map(|p|p.id()),"path":["providerId"],
                "message":r#"Invalid option: expected one of "jules"|"devin"|"codex-cloud"|"cursor-cloud""#}));
        }
        match schema {
            Task => errors.task(&mut v),
            Credential => {
                errors.text(v.get("apiKey"), &["apiKey"], false);
                if let Some(url) = v.get("baseUrl") {
                    errors.text(Some(url), &["baseUrl"], true);
                }
            }
            Action => match v["action"].as_str() {
                Some("approve" | "cancel") => {},
                Some("message") => errors.text(v.get("message"), &["message"], false),
                _ => errors.0.push(json!({
                    "code": "invalid_union", "errors": [], "note": "No matching discriminator",
                    "discriminator": "action", "options": ["approve","message","cancel"], "path":["action"],
                    "message":"Invalid discriminator value. Expected 'approve' | 'message' | 'cancel'"
                })),
            },
        }
    }
    if errors.0.is_empty() {
        // z.string().url() trims the returned value as well as validating it.
        let url = match schema {
            Task => v.pointer_mut("/source/repoUrl"),
            Credential => v.get_mut("baseUrl"),
            Action => None,
        };
        if let Some(Value::String(raw)) = url {
            *raw = raw.trim().to_owned();
        }
        Ok(v)
    } else {
        Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Validation failed","details":errors.0})),
            )
                .into_response(),
        ))
    }
}
