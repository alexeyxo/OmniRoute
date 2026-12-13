use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use qrcode::{Color, EcLevel, QrCode};
use rand::Rng;
use ring::hmac;

fn png_uri(uri: &str) -> Result<String> {
    let code = QrCode::with_error_correction_level(uri.as_bytes(), EcLevel::M)?;
    let width = code.width();
    let mut pixels = vec![255; 240 * 240];
    for y in 0..240 {
        for x in 0..240 {
            let col = x * (width + 2) / 240;
            let row = y * (width + 2) / 240;
            if (1..=width).contains(&col)
                && (1..=width).contains(&row)
                && code[(col - 1, row - 1)] == Color::Dark
            {
                pixels[y * 240 + x] = 0;
            }
        }
    }
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 240, 240);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&pixels)?;
    Ok(format!("data:image/png;base64,{}", STANDARD.encode(bytes)))
}
pub(super) fn enrollment() -> Result<Value> {
    let secret = data_encoding::BASE32_NOPAD.encode(&rand::random::<[u8; 20]>());
    let uri = format!(
        "otpauth://totp/OmniRoute%3Aadmin?secret={secret}&issuer=OmniRoute&algorithm=SHA1&digits=6&period=30"
    );
    Ok(json!({"secret":secret,"otpauthUri":uri,"qrCodeDataUri":png_uri(&uri)?}))
}

pub(super) fn backups() -> Result<(Vec<String>, Vec<String>)> {
    let mut rng = rand::rng();
    let mut codes = Vec::new();
    let mut hashes = Vec::new();
    let alphabet = b"ABCDEFGHJKMNPQRSTVWXYZ23456789";
    for _ in 0..10 {
        let mut code: String = (0..10)
            .map(|_| alphabet[rng.random_range(0..alphabet.len())] as char)
            .collect();
        hashes.push(bcrypt::hash(&code, 10)?);
        code.insert(5, '-');
        codes.push(code);
    }
    Ok((codes, hashes))
}

fn decode(secret: &str) -> Option<Vec<u8>> {
    // Existing authenticator seeds can have a partial final Base32 symbol.
    let mut bytes = Vec::new();
    let mut acc = 0u16;
    let mut bits = 0;
    for b in secret
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
    {
        let index = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .iter()
            .position(|c| *c == b.to_ascii_uppercase())?;
        acc = (acc << 5) | index as u16;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
        }
    }
    (!bytes.is_empty()).then_some(bytes)
}
fn hotp(key: &hmac::Key, counter: u64) -> String {
    let digest = hmac::sign(key, &counter.to_be_bytes());
    let b = digest.as_ref();
    let i = (b[b.len() - 1] & 15) as usize;
    let n = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) & 0x7fff_ffff;
    format!("{:06}", n % 1_000_000)
}
fn digits(input: &str) -> Option<String> {
    let s: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    (s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit())).then_some(s)
}
pub(super) fn match_code(secret: &str, input: &str) -> Option<u64> {
    let code = digits(input)?;
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &decode(secret)?);
    let now = routing::timestamp() / 30;
    let mut matched = None;
    for step in now.saturating_sub(1)..=now + 1 {
        if bool::from(hotp(&key, step).as_bytes().ct_eq(code.as_bytes())) && matched.is_none() {
            matched = Some(step);
        }
    }
    matched
}

// A malformed record must never make a password sufficient for login.
pub(super) fn state(db: &Connection) -> Result<Option<Value>> {
    let row: Option<String> = db
        .query_row(
            "SELECT value FROM key_value WHERE namespace='dashboardMfa' AND key='state'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = row else { return Ok(None) };
    let v = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
    Ok((v["enabled"] != false).then_some(v))
}
pub(super) fn count(v: &Value) -> usize {
    v["backupCodeHashes"]
        .as_array()
        .map_or(0, |a| a.iter().filter(|s| s.is_string()).count())
}
pub(super) enum Proof {
    Totp(u64),
    Backup(String),
    Recovery,
}
pub(super) async fn check(app: &App, v: &Value, code: String) -> Option<Proof> {
    if digits(&code).is_some() {
        let secret = app
            .shared
            .as_ref()?
            .decode(v["secret"].as_str()?.to_owned())
            .ok()?;
        return match_code(&secret, &code).map(Proof::Totp);
    }
    let candidate: String = code
        .to_uppercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if candidate.len() != 10 {
        return None;
    }
    let hashes = v["backupCodeHashes"].as_array()?.clone();
    tokio::task::spawn_blocking(move || {
        for hash in hashes.iter().filter_map(Value::as_str) {
            if bcrypt::verify(&candidate, hash).unwrap_or(false) {
                return Some(Proof::Backup(hash.to_owned()));
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

// Verify bcrypt outside the database queue, then re-read and consume inside
// the transaction. A different enrollment cannot inherit an in-flight proof.
pub(super) fn consume(
    db: &Connection,
    snapshot: &Value,
    proof: Proof,
    disable: bool,
) -> Result<Option<(&'static str, usize)>> {
    let Some(mut current) = state(db)? else {
        return Ok(None);
    };
    if current["secret"] != snapshot["secret"] || current["enabledAt"] != snapshot["enabledAt"] {
        return Ok(None);
    }
    let method = match proof {
        Proof::Totp(n) => {
            if current["lastTotpCounter"]
                .as_u64()
                .is_some_and(|last| n <= last)
            {
                return Ok(None);
            }
            current["lastTotpCounter"] = json!(n);
            "totp"
        }
        Proof::Backup(hash) => {
            let Some(list) = current["backupCodeHashes"].as_array_mut() else {
                return Ok(None);
            };
            let Some(i) = list.iter().position(|v| v == &hash) else {
                return Ok(None);
            };
            list.remove(i);
            "backup_code"
        }
        Proof::Recovery if disable => "recovery_switch",
        Proof::Recovery => return Ok(None),
    };
    if disable {
        db.execute(
            "DELETE FROM key_value WHERE namespace='dashboardMfa' AND key='state'",
            [],
        )?;
    } else {
        native::put(db, "dashboardMfa", "state", &current)?;
    }
    Ok(Some((method, count(&current))))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc4226_vectors() {
        let bytes = decode("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ").unwrap();
        let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &bytes);
        assert_eq!(hotp(&key, 0), "755224");
        assert_eq!(hotp(&key, 1), "287082");
        assert_eq!(hotp(&key, 9), "520489");
    }
}
