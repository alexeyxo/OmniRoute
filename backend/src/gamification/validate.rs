use super::*;
fn issues(v: &Value, fields: &[&str]) -> Vec<Value> {
    let mut errors = vec![];
    if !v.is_object() {
        let message = validation::field(&json!({"type":"object"}), Some(v)).unwrap_err();
        return vec![
            json!({"expected":"object","code":"invalid_type","path":[],"message":message}),
        ];
    }
    for &name in fields {
        let number = matches!(name, "amount" | "maxUses");
        let optional = matches!(name, "reason" | "serverUrl" | "maxUses");
        if optional && v.get(name).is_none() {
            continue;
        }
        let schema = match name {
            "amount" => json!({"type":"number","exclusiveMinimum":0}),
            "maxUses" => json!({"type":"integer","exclusiveMinimum":0}),
            _ => json!({"type":"string","minLength":i32::from(!optional&&name!="url")}),
        };
        if let Err(msg) = validation::field(&schema, v.get(name)) {
            let kind = if number { "number" } else { "string" };
            let error = if msg.starts_with("Too small") {
                json!({"origin":kind,"code":"too_small","minimum":i32::from(!number),"inclusive":!number,"path":[name],"message":msg})
            } else if name == "maxUses" && v[name].is_number() {
                json!({"expected":"int","format":"safeint","code":"invalid_type","path":[name],"message":msg})
            } else {
                json!({"expected":kind,"code":"invalid_type","path":[name],"message":msg})
            };
            errors.push(error);
        } else if name == "url" && reqwest::Url::parse(v[name].as_str().unwrap()).is_err() {
            errors.push(json!({"code":"invalid_format","format":"url","path":[name],"message":"Invalid URL"}));
        } else if name == "maxUses" && v[name].as_f64().is_some_and(|n| n > 9007199254740991.) {
            errors.push(json!({"code":"too_big","maximum":9007199254740991_i64,"note":"Integers must be within the safe integer range.","origin":"int","inclusive":true,"path":[name],"message":"Too big: expected int to be <=9007199254740991"}));
        }
    }
    errors
}
pub(super) fn invalid_fields(v: &Value, fields: &[&str]) -> Option<Response> {
    let errors = issues(v, fields);
    (!errors.is_empty()).then(|| {
        (
            StatusCode::BAD_REQUEST,
            native::CORS,
            Json(json!({"error":"Invalid request","details":errors})),
        )
            .into_response()
    })
}
