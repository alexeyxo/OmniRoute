//! WebAuthn protocol and the COSE encoding used by the TypeScript store.
use super::*;
use hmac::{Hmac, Mac};
use serde_cbor_2::{self as cbor, Value as Cbor};
use webauthn_rs_core::{WebauthnCore, proto::*};

pub(super) enum StateData {
    Register(RegistrationState),
    Login(AuthenticationState),
}

pub(super) struct Rp {
    pub origin: String,
    pub host: String,
    core: WebauthnCore,
}

impl Rp {
    pub fn resolve(h: &HeaderMap, peer: Option<IpAddr>) -> Option<Self> {
        let origin = h.get(header::ORIGIN)?.to_str().ok()?;
        let url = reqwest::Url::parse(origin).ok()?;
        let host = url.domain()?;
        if url.origin().ascii_serialization() != origin
            || !(url.scheme() == "https"
                || url.scheme() == "http" && (host == "localhost" || host.ends_with(".localhost")))
        {
            return None;
        }
        let matches_host = |key: &str| {
            h.get(key)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())
                .is_some_and(|a| !a.as_str().contains('@') && a.host().eq_ignore_ascii_case(host))
        };
        let configured = [
            "OMNIROUTE_PUBLIC_BASE_URL",
            "NEXT_PUBLIC_BASE_URL",
            "NEXT_PUBLIC_APP_URL",
        ]
        .iter()
        .filter_map(|k| reqwest::Url::parse(env::var(k).ok()?.trim()).ok())
        .any(|v| v.domain() == Some(host));
        let mode = env::var("OMNIROUTE_TRUST_PROXY")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let proxy = peer.is_some_and(|ip| match mode.as_str() {
            "true" | "1" | "loopback" => ip.is_loopback(),
            "lan" | "private" => {
                ip.is_loopback()
                    || match ip {
                        IpAddr::V4(v) => v.is_private(),
                        IpAddr::V6(v) => v.is_unique_local(),
                    }
            }
            _ => false,
        });
        if !(matches_host("host") || configured || proxy && matches_host("x-forwarded-host")) {
            return None;
        }
        // Exact origin including port, no subdomain expansion or cross-origin frames.
        let host = host.to_string();
        let core = WebauthnCore::new_unsafe_experts_only(
            "OmniRoute",
            &host,
            vec![url],
            Duration::from_secs(60),
            Some(false),
            Some(false),
        );
        Some(Self {
            origin: origin.into(),
            host,
            core,
        })
    }

    pub fn options(&self, registration: Option<(&str, Vec<Value>)>) -> Result<(Value, StateData)> {
        let required = UserVerificationPolicy::Required;
        if let Some((secret, excluded)) = registration {
            let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.trim().as_bytes())?;
            mac.update(b"omniroute-passkey-user-id");
            let user_id = mac.finalize().into_bytes();
            let builder = self
                .core
                .new_challenge_register_builder(&user_id, "admin", "OmniRoute admin")?
                .user_verification_policy(required)
                .require_resident_key(true)
                .credential_algorithms(vec![COSEAlgorithm::ES256, COSEAlgorithm::RS256]);
            let (options, state) = self.core.generate_challenge_register(builder)?;
            let mut value = serde_json::to_value(options.public_key)?;
            value["excludeCredentials"] = json!(excluded);
            value["extensions"] = json!({"credProps":true});
            value["hints"] = json!([]);
            Ok((value, StateData::Register(state)))
        } else {
            let builder = self
                .core
                .new_challenge_authenticate_builder(vec![], Some(required))?;
            let (options, state) = self.core.generate_challenge_authenticate(builder)?;
            Ok((
                serde_json::to_value(options.public_key)?,
                StateData::Login(state),
            ))
        }
    }

    pub fn register(&self, mut body: Value, state: RegistrationState) -> Result<NewKey> {
        let name = passkeys::clean_name(body["name"].as_str().unwrap_or_default());
        let transports = body["response"]["transports"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|v| {
                matches!(
                    *v,
                    "ble" | "cable" | "hybrid" | "internal" | "nfc" | "smart-card" | "usb"
                )
            })
            .collect::<Vec<_>>();
        let transports = serde_json::to_string(&transports)?;
        // Hints are unsigned. Unknown transport names must not break attestation.
        body["response"]
            .as_object_mut()
            .unwrap()
            .remove("transports");
        let input: RegisterPublicKeyCredential = serde_json::from_value(body)?;
        ensure!(input.id == B64.encode(&input.raw_id));
        let credential = self.core.register_credential(&input, &state, None)?;
        ensure!(credential.user_verified && credential.cred_id == input.raw_id);
        let public_key = encoded_cose(&input.response.attestation_object, &credential)?;
        Ok(NewKey {
            id: input.id,
            name,
            transports,
            public_key,
            counter: credential.counter,
            multi: credential.backup_eligible,
            backed_up: credential.backup_state,
        })
    }

    pub fn login(
        &self,
        body: Value,
        state: AuthenticationState,
        stored: &StoredKey,
    ) -> Result<u32> {
        let input: PublicKeyCredential = serde_json::from_value(body)?;
        ensure!(input.id == B64.encode(&input.raw_id));
        let value: Cbor = cbor::from_slice(&B64.decode(&stored.public_key)?)?;
        let cred = COSEKey::try_from(&value)?;
        ensure!(matches!(
            cred.type_,
            COSEAlgorithm::ES256 | COSEAlgorithm::RS256
        ));
        let mut credential = Credential::from(CredentialV3 {
            cred_id: B64.decode(&input.id)?,
            cred,
            counter: stored.counter,
            verified: true,
            registration_policy: UserVerificationPolicy::Required,
        });
        credential.backup_eligible = stored.multi;
        credential.backup_state = stored.backed_up;
        let verified = self
            .core
            .authenticate_single_credential(&input, &state, &credential)?;
        ensure!(verified.user_verified());
        Ok(verified.counter())
    }
}

// authData = RP hash + flags + counter + AAGUID + ID length + ID + COSE + optional extensions.
// Keep only the first CBOR item after the ID and check it against the verified key.
fn encoded_cose(object: &[u8], credential: &Credential) -> Result<String> {
    use serde::Deserialize;
    let Cbor::Map(map) = cbor::from_slice(object)? else {
        anyhow::bail!("missing attestation")
    };
    let Some(Cbor::Bytes(data)) = map.get(&Cbor::Text("authData".into())) else {
        anyhow::bail!("missing authenticator data")
    };
    let raw = data
        .get(55 + credential.cred_id.len()..)
        .ok_or_else(|| anyhow::anyhow!("missing key"))?;
    let mut decoder = cbor::Deserializer::from_slice(raw);
    let value = Cbor::deserialize(&mut decoder)?;
    ensure!(COSEKey::try_from(&value)? == credential.cred);
    Ok(B64.encode(&raw[..decoder.byte_offset()]))
}

pub(super) struct NewKey {
    pub id: String,
    pub name: String,
    pub transports: String,
    pub public_key: String,
    pub counter: u32,
    pub multi: bool,
    pub backed_up: bool,
}
pub(super) struct StoredKey {
    pub public_key: String,
    pub counter: u32,
    pub multi: bool,
    pub backed_up: bool,
}
