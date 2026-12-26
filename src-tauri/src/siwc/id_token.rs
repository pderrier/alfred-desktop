//! ID-token validation for Sign in with ChatGPT ("Validate the ID token and
//! ChatGPT plan permission"): RS256 signature against OpenAI's published JWKS,
//! then issuer, audience (issued client ID), expiry, nonce and subject.
//!
//! Only keys from the configured JWKS URL are trusted — never a key URL found
//! in the token. Verification uses `ring` (already linked through rustls).

use std::time::Duration;

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::signature::{RsaPublicKeyComponents, RSA_PKCS1_2048_8192_SHA256};
use serde_json::Value;

/// Clock tolerance applied to `exp` / `iat`, as in the SIWC examples.
const CLOCK_TOLERANCE_SECS: i64 = 5;

/// What a valid ID token must match.
pub struct Expected<'a> {
    pub issuer: &'a str,
    pub client_id: &'a str,
    pub nonce: &'a str,
}

/// Validated identity claims kept by Alfred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityClaims {
    pub subject: String,
    pub email: Option<String>,
}

fn invalid(reason: &str) -> anyhow::Error {
    anyhow!("chatgpt_id_token_invalid:{reason}")
}

fn decode_json_segment(segment: &str) -> Result<Value> {
    let bytes = URL_SAFE_NO_PAD
        .decode(segment.trim_end_matches('='))
        .map_err(|_| invalid("segment is not base64url"))?;
    serde_json::from_slice(&bytes).map_err(|_| invalid("segment is not JSON"))
}

fn b64_field(key: &Value, name: &str) -> Result<Vec<u8>> {
    let raw = key
        .get(name)
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid("jwk without n/e"))?;
    URL_SAFE_NO_PAD
        .decode(raw.trim_end_matches('='))
        .map_err(|_| invalid("jwk n/e is not base64url"))
}

/// Find the single RSA signing key with `kid` in a JWKS document.
fn select_key<'a>(jwks: &'a Value, kid: &str) -> Result<&'a Value> {
    let keys = jwks
        .get("keys")
        .and_then(|k| k.as_array())
        .ok_or_else(|| invalid("jwks without keys"))?;
    let mut matching = keys.iter().filter(|k| k.get("kid").and_then(|v| v.as_str()) == Some(kid));
    let key = matching.next().ok_or_else(|| invalid("no jwks key for kid"))?;
    if matching.next().is_some() {
        return Err(invalid("ambiguous jwks kid"));
    }
    let field = |name: &str| key.get(name).and_then(|v| v.as_str());
    if field("kty") != Some("RSA")
        || field("alg").is_some_and(|a| a != "RS256")
        || field("use").is_some_and(|u| u != "sig")
    {
        return Err(invalid("jwks key is not an RS256 signing key"));
    }
    Ok(key)
}

fn audience_matches(aud: Option<&Value>, client_id: &str) -> bool {
    match aud {
        Some(Value::String(s)) => s == client_id,
        Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(client_id)),
        _ => false,
    }
}

/// Verify the token's signature with `jwks` and check its claims at `now_secs`.
pub fn validate(token: &str, jwks: &Value, expected: &Expected<'_>, now_secs: i64) -> Result<IdentityClaims> {
    let parts: Vec<&str> = token.split('.').collect();
    let [header_b64, payload_b64, signature_b64] = parts[..] else {
        return Err(invalid("not a compact JWS"));
    };
    let header = decode_json_segment(header_b64)?;
    if header.get("alg").and_then(|v| v.as_str()) != Some("RS256") {
        return Err(invalid("alg is not RS256"));
    }
    let kid = header
        .get("kid")
        .and_then(|v| v.as_str())
        .filter(|k| !k.trim().is_empty())
        .ok_or_else(|| invalid("missing kid"))?;
    let key = select_key(jwks, kid)?;
    let components = RsaPublicKeyComponents { n: b64_field(key, "n")?, e: b64_field(key, "e")? };
    let signature = URL_SAFE_NO_PAD
        .decode(signature_b64)
        .map_err(|_| invalid("signature is not base64url"))?;
    let signed = format!("{header_b64}.{payload_b64}");
    components
        .verify(&RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &signature)
        .map_err(|_| invalid("bad signature"))?;

    let claims = decode_json_segment(payload_b64)?;
    if claims.get("iss").and_then(|v| v.as_str()) != Some(expected.issuer) {
        return Err(invalid("issuer mismatch"));
    }
    if !audience_matches(claims.get("aud"), expected.client_id) {
        return Err(invalid("audience mismatch"));
    }
    let exp = claims.get("exp").and_then(|v| v.as_i64()).ok_or_else(|| invalid("missing exp"))?;
    if exp + CLOCK_TOLERANCE_SECS <= now_secs {
        return Err(invalid("expired"));
    }
    if let Some(iat) = claims.get("iat") {
        let iat = iat.as_i64().ok_or_else(|| invalid("iat is not numeric"))?;
        if iat > now_secs + CLOCK_TOLERANCE_SECS {
            return Err(invalid("issued in the future"));
        }
    }
    let nonce = claims.get("nonce").and_then(|v| v.as_str()).unwrap_or_default();
    if nonce.is_empty() || !super::oauth::constant_time_eq(nonce, expected.nonce) {
        return Err(invalid("nonce mismatch"));
    }
    let subject = claims
        .get("sub")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("missing sub"))?
        .to_string();
    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from);
    Ok(IdentityClaims { subject, email })
}

/// Fetch the JWKS document from the configured (never token-supplied) URL.
pub fn fetch_jwks(url: &str) -> Result<Value> {
    crate::net::agent_builder()
        .timeout(Duration::from_secs(15))
        .redirects(0)
        .build()
        .get(url)
        .call()
        .map_err(|e| anyhow!("chatgpt_signin_unavailable:could not load OpenAI signing keys ({e})"))?
        .into_json()
        .map_err(|e| anyhow!("chatgpt_signin_unavailable:invalid OpenAI signing keys ({e})"))
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Test-only RS256 signer backed by a fixture key (never used at runtime).
    use super::*;
    use ring::signature::RsaKeyPair;

    const TEST_KEY_PK8: &[u8] = include_bytes!("../../test-fixtures/siwc/test-only-rsa2048.pk8");

    pub fn key_pair() -> RsaKeyPair {
        RsaKeyPair::from_pkcs8(TEST_KEY_PK8).expect("test fixture key")
    }

    /// JWKS exposing the fixture key under `kid`.
    pub fn jwks(kid: &str) -> Value {
        let kp = key_pair();
        let comps = RsaPublicKeyComponents::<Vec<u8>>::from(kp.public());
        serde_json::json!({ "keys": [{
            "kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid,
            "n": URL_SAFE_NO_PAD.encode(&comps.n),
            "e": URL_SAFE_NO_PAD.encode(&comps.e),
        }]})
    }

    /// Sign `claims` as an RS256 JWT with header `kid`.
    pub fn sign(kid: &str, claims: &Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(serde_json::json!({"alg": "RS256", "kid": kid, "typ": "JWT"}).to_string());
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signed = format!("{header}.{payload}");
        let kp = key_pair();
        let mut sig = vec![0u8; kp.public().modulus_len()];
        kp.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), signed.as_bytes(), &mut sig)
            .expect("sign");
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(sig))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{jwks, sign};
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_790_032_600;

    fn claims() -> Value {
        json!({
            "iss": "https://auth.openai.com",
            "aud": "oaiapp_issued",
            "sub": "user-sub-1",
            "email": "user@example.com",
            "nonce": "nonce-1",
            "iat": NOW - 10,
            "exp": NOW + 3600,
        })
    }

    fn expected() -> Expected<'static> {
        Expected { issuer: "https://auth.openai.com", client_id: "oaiapp_issued", nonce: "nonce-1" }
    }

    fn check(token: &str) -> Result<IdentityClaims> {
        validate(token, &jwks("k1"), &expected(), NOW)
    }

    fn err_of(token: &str) -> String {
        check(token).unwrap_err().to_string()
    }

    fn with(field: &str, value: Value) -> Value {
        let mut c = claims();
        c[field] = value;
        c
    }

    #[test]
    fn valid_token_yields_subject_and_email() {
        let id = check(&sign("k1", &claims())).unwrap();
        assert_eq!(id, IdentityClaims { subject: "user-sub-1".into(), email: Some("user@example.com".into()) });
    }

    #[test]
    fn audience_may_be_an_array() {
        assert!(check(&sign("k1", &with("aud", json!(["other", "oaiapp_issued"])))).is_ok());
        assert!(err_of(&sign("k1", &with("aud", json!(["other"])))).contains("audience mismatch"));
    }

    #[test]
    fn nonce_issuer_audience_expiry_and_subject_are_enforced() {
        assert!(err_of(&sign("k1", &with("nonce", json!("replayed")))).contains("nonce mismatch"));
        let mut no_nonce = claims();
        no_nonce.as_object_mut().unwrap().remove("nonce");
        assert!(err_of(&sign("k1", &no_nonce)).contains("nonce mismatch"));
        assert!(err_of(&sign("k1", &with("iss", json!("https://evil.example")))).contains("issuer mismatch"));
        assert!(err_of(&sign("k1", &with("aud", json!("dynamic_agent_client")))).contains("audience mismatch"));
        assert!(err_of(&sign("k1", &with("exp", json!(NOW - 60)))).contains("expired"));
        assert!(check(&sign("k1", &with("exp", json!(NOW - 2)))).is_ok(), "within clock tolerance");
        assert!(err_of(&sign("k1", &with("iat", json!(NOW + 600)))).contains("future"));
        assert!(err_of(&sign("k1", &with("sub", json!("")))).contains("missing sub"));
    }

    #[test]
    fn signature_and_key_selection_are_enforced() {
        let token = sign("k1", &claims());
        // Unknown kid.
        assert!(validate(&token, &jwks("k2"), &expected(), NOW).unwrap_err().to_string().contains("no jwks key"));
        // Tampered payload keeps the old signature.
        let parts: Vec<&str> = token.split('.').collect();
        let forged_payload = URL_SAFE_NO_PAD.encode(with("sub", json!("attacker")).to_string());
        let forged = format!("{}.{}.{}", parts[0], forged_payload, parts[2]);
        assert!(err_of(&forged).contains("bad signature"));
        // alg=none / HS256 are refused before any key lookup.
        let none_header = URL_SAFE_NO_PAD.encode(json!({"alg": "none", "kid": "k1"}).to_string());
        assert!(err_of(&format!("{none_header}.{}.", parts[1])).contains("alg is not RS256"));
        // Non-RSA key under the right kid.
        let mut bad_jwks = jwks("k1");
        bad_jwks["keys"][0]["kty"] = json!("EC");
        assert!(validate(&token, &bad_jwks, &expected(), NOW).unwrap_err().to_string().contains("not an RS256"));
        assert!(err_of("only.two").contains("not a compact JWS"));
    }
}
