use super::*;
fn text(v: &Value, min: usize, max: usize) -> bool {
    v.as_str()
        .is_some_and(|s| (min..=max).contains(&s.encode_utf16().count()))
}
fn optional(v: &Value, key: &str, max: usize) -> bool {
    v.get(key).is_none_or(|s| text(s, 0, max))
}
pub(super) fn validate(v: &Value, register: bool, verify: bool) -> bool {
    if register && !(text(&v["currentPassword"], 1, 200) && optional(v, "name", 64)) {
        return false;
    }
    if !verify {
        return true;
    }
    let response = &v["response"];
    let common = v["id"].as_str().is_some_and(|s| {
        (1..=1024).contains(&s.len())
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    }) && text(&v["rawId"], 1, 4096)
        && v["type"] == "public-key"
        && text(&response["clientDataJSON"], 1, 20000)
        && v.get("clientExtensionResults").is_none_or(Value::is_object)
        && v.get("authenticatorAttachment")
            .is_none_or(|s| s == "platform" || s == "cross-platform");
    common
        && if register {
            text(&response["attestationObject"], 1, 20000)
                && optional(response, "publicKey", 20000)
                && optional(response, "authenticatorData", 20000)
                && response
                    .get("publicKeyAlgorithm")
                    .is_none_or(Value::is_number)
                && response.get("transports").is_none_or(|a| {
                    a.as_array().is_some_and(|items| {
                        items.len() <= 8 && items.iter().all(|s| text(s, 0, 32))
                    })
                })
        } else {
            text(&response["authenticatorData"], 1, 20000)
                && text(&response["signature"], 1, 4096)
                && optional(response, "userHandle", 4096)
        }
}
