use super::*;
use jsonwebtoken::{decode_header, jwk::Jwk};

impl Provider {
    pub(super) async fn exchange(
        &self,
        code: &str,
        verifier: Option<&str>,
    ) -> Result<String, &'static str> {
        let endpoint = self
            .endpoint("token_endpoint", "token")
            .ok_or("token_exchange")?;
        let mut fields = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("client_id", &self.client_id),
            ("client_secret", &self.secret),
        ];
        if let Some(value) = verifier {
            fields.push(("code_verifier", value));
        }
        let res = self
            .http
            .post(endpoint)
            .timeout(Duration::from_secs(10))
            .form(&fields)
            .send()
            .await
            .map_err(|_| "token_exchange")?;
        if !res.status().is_success() {
            return Err("token_exchange");
        }
        let data: Value = res.json().await.map_err(|_| "token_response")?;
        if !data.is_object() {
            return Err("token_response");
        }
        data["id_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or("no_id_token")
    }

    pub(super) async fn verify(&self, token: &str) -> Option<Value> {
        let header = decode_header(token).ok()?;
        let algorithm = header.alg;
        // Only asymmetric verification keys from the configured provider are eligible.
        let kind = match algorithm {
            Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::PS256
            | Algorithm::PS384
            | Algorithm::PS512 => "RSA",
            Algorithm::ES256 | Algorithm::ES384 => "EC",
            Algorithm::EdDSA => "OKP",
            _ => return None,
        };
        let endpoint = self.endpoint("jwks_uri", "jwks")?;
        let res = self.http.get(endpoint).send().await.ok()?;
        if !res.status().is_success() {
            return None;
        }
        let jwks: Value = res.json().await.ok()?;
        let mut issuers = vec![self.issuer.clone(), format!("{}/", self.issuer)];
        if let Some(issuer) = self.metadata["issuer"]
            .as_str()
            .map(|s| s.trim().trim_end_matches('/'))
            .filter(|s| !s.is_empty())
        {
            issuers.extend([issuer.to_string(), format!("{issuer}/")]);
        }
        let mut policy = Validation::new(algorithm);
        policy.leeway = 0;
        policy.validate_nbf = true;
        policy.set_required_spec_claims(&["iss", "aud", "exp"]);
        policy.set_issuer(&issuers);
        policy.set_audience(&[&self.client_id]);
        let alg = json!(algorithm);
        for key in jwks["keys"].as_array()? {
            if key["kty"] != kind
                || header.kid.as_ref().is_some_and(|id| key["kid"] != *id)
                || key.get("alg").is_some_and(|v| v != &alg)
                || key.get("use").is_some_and(|v| v != "sig")
                || key.get("key_ops").is_some_and(|ops| {
                    !ops.as_array()
                        .is_some_and(|list| list.iter().any(|op| op == "verify"))
                })
            {
                continue;
            }
            let Ok(jwk) = serde_json::from_value::<Jwk>(key.clone()) else {
                continue;
            };
            let Ok(key) = DecodingKey::from_jwk(&jwk) else {
                continue;
            };
            if let Ok(result) = decode::<Value>(token, &key, &policy) {
                return Some(result.claims);
            }
        }
        None
    }
}
