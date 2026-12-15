use super::*;
use axum::http::{HeaderName, HeaderValue};
use std::net::IpAddr;

fn valid_host(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(addr) => {
            !addr.is_link_local()
                && !matches!(
                    addr.octets(),
                    [100, 100, 100, 200] | [168, 63, 129, 16] | [192, 0, 0, 192]
                )
        }
        IpAddr::V6(addr) => {
            if addr.segments() == [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254] {
                return false;
            }
            if let Some(v4) = addr.to_ipv4() {
                return valid_host(v4.into());
            }
            let b = addr.octets();
            let offset = if b[..2] == [32, 2] {
                2
            } else if addr.segments()[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                12
            } else {
                return true;
            };
            valid_host(
                std::net::Ipv4Addr::new(b[offset], b[offset + 1], b[offset + 2], b[offset + 3])
                    .into(),
            )
        }
    }
}
fn endpoint(text: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(text) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.trim_matches(['[', ']']).trim_end_matches('.');
    matches!(u.scheme(), "http" | "https")
        && u.username().is_empty()
        && u.password().is_none()
        && u.fragment().is_none()
        && !matches!(host, "metadata.google.internal" | "metadata.goog")
        && host.parse().map(valid_host).unwrap_or(true)
}
fn header(name: &str, value: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "host" | "connection" | "content-length" | "transfer-encoding"
    ) && HeaderName::from_bytes(name.as_bytes()).is_ok()
        && HeaderValue::from_str(value).is_ok()
}
fn headers(v: &Value) -> Result<Value, &'static str> {
    let err = "Invalid OTLP headers";
    let text = if let Some(s) = v.as_str() {
        s.to_owned()
    } else if v
        .as_object()
        .is_some_and(|m| m.values().all(Value::is_string))
    {
        v.to_string()
    } else {
        return Err("Invalid input");
    };
    if text.encode_utf16().count() > 65536 {
        return Err("Too big: expected string to have <=65536 characters");
    }
    let valid = if text.trim_start().starts_with('{') {
        serde_json::from_str::<BTreeMap<String, String>>(&text)
            .is_ok_and(|m| m.iter().all(|(k, v)| header(k, v)))
    } else {
        text.lines().filter(|s| !s.trim().is_empty()).all(|s| {
            s.split_once(':')
                .is_some_and(|(k, v)| header(k.trim(), v.trim()))
        })
    };
    if !valid {
        return Err(err);
    }
    Ok(json!(text))
}
fn list(name: &str, value: &Value, errors: &mut Vec<Value>) -> Value {
    let names = name == "requestHeaderAllowlist";
    let mut items = if let Some(text) = value.as_str() {
        text.split([',', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| json!(s))
            .collect::<Vec<_>>()
    } else if let Some(a) = value.as_array().filter(|a| a.iter().all(Value::is_string)) {
        a.clone()
    } else {
        errors.push(issue(name, "Invalid input"));
        return Value::Null;
    };
    let max = if names { 64 } else { 100 };
    if items.len() > max {
        errors.push(issue(
            name,
            &format!("Too big: expected array to have <={max} items"),
        ))
    }
    for (i, v) in items.iter_mut().enumerate() {
        let t = v.as_str().unwrap();
        let key = format!("{name}.{i}");
        let def = json!({"type":"string","minLength":1,"maxLength":if names{257}else{256}});
        if let Err(msg) = validation::field(&def, Some(v)) {
            errors.push(issue(&key, &msg))
        }
        if names {
            let prefix = t.strip_suffix('*').unwrap_or(t);
            if prefix.len() > 256
                || prefix.contains('*')
                || HeaderName::from_bytes(prefix.as_bytes()).is_err()
            {
                errors.push(issue(
                    &key,
                    "Use exact header names or a nonempty prefix followed by *",
                ));
            }
            *v = json!(t.to_ascii_lowercase());
        }
    }
    if names {
        let mut seen = std::collections::BTreeSet::new();
        items.retain(|v| seen.insert(v.as_str().unwrap().to_owned()));
    }
    Value::Array(items)
}
fn issue(field: &str, message: &str) -> Value {
    json!({"field":field,"message":message})
}
pub(super) fn fields(spec: &Value, input: &Value) -> (Value, Vec<Value>) {
    let mut out = json!({});
    let mut errors = vec![];
    if !input.is_object() {
        let msg = validation::field(&json!({"type":"object"}), Some(input)).unwrap_err();
        return (out, vec![issue("", &msg)]);
    }
    for field in spec.as_array().unwrap() {
        let name = field[0].as_str().unwrap();
        let def = &field[1];
        if input.get(name).is_none() && field[2] != true {
            match name {
                "headers" => out[name] = json!(""),
                "requestHeaderAllowlist" => out[name] = json!([]),
                "paths" => {
                    out[name] = json!(["/v1/chat/completions", "/v1/responses", "/v1/messages"])
                }
                _ => {
                    if let Some(default) = def.get("default") {
                        out[name] = default.clone()
                    }
                }
            }
            continue;
        }
        let v = &input[name];
        let result = match name {
            "headers" => headers(v).map_err(String::from),
            "requestHeaderAllowlist" | "paths" => Ok(list(name, v, &mut errors)),
            _ => validation::field(def, input.get(name)),
        };
        match result {
            Ok(val) => out[name] = val,
            Err(msg) => errors.push(issue(name, &msg)),
        }
        let Some(t) = v.as_str() else { continue };
        let reason = match name {
            "datasetId" | "tableId"
                if t.is_empty() || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                if name == "tableId" {
                    "Table id must match [A-Za-z0-9_]+"
                } else {
                    "Dataset id must match [A-Za-z0-9_]+"
                }
            }
            "identitySalt"
                if t.len() != 64
                    || !t
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) =>
            {
                "Invalid identity salt"
            }
            "endpoint" if !endpoint(t) => {
                "Invalid OTLP endpoint: use an HTTP(S) traces URL without credentials or a metadata host"
            }
            _ => continue,
        };
        errors.push(issue(name, reason));
    }
    (out, errors)
}
