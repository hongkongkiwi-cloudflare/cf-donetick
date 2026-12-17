// Minimal JWT helpers for HS256 (session tokens) and RS256 (Apple ID tokens,
// FCM service-account assertions). The jsonwebtoken crate pulls in ring, which
// does not link for wasm32-unknown-unknown on all hosts.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use rsa::pkcs1v15::{Signature, SigningKey, VerifyingKey};
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::{SignatureEncoding, Signer, Verifier};
use rsa::{BigUint, RsaPrivateKey, RsaPublicKey};
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

fn b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

fn unb64url(text: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|e| format!("invalid base64: {e}"))
}

fn split(token: &str) -> Result<(&str, &str, &str), String> {
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
        return Err("malformed token".into());
    };
    if parts.next().is_some() {
        return Err("malformed token".into());
    }
    Ok((h, p, s))
}

fn decode_json<T: DeserializeOwned>(part: &str) -> Result<T, String> {
    let bytes = unb64url(part)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid json: {e}"))
}

pub fn encode_hs256<T: Serialize>(claims: &T, secret: &[u8]) -> Result<String, String> {
    let header = b64url(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload_bytes = serde_json::to_vec(claims).map_err(|e| e.to_string())?;
    let payload = b64url(&payload_bytes);
    let signing_input = format!("{header}.{payload}");
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|e| e.to_string())?;
    mac.update(signing_input.as_bytes());
    let sig = mac.finalize().into_bytes();
    Ok(format!("{signing_input}.{}", b64url(&sig)))
}

pub fn decode_hs256<T: DeserializeOwned>(token: &str, secret: &[u8]) -> Result<T, String> {
    let (header_b64, payload_b64, sig_b64) = split(token)?;
    let header: serde_json::Value = decode_json(header_b64)?;
    if header.get("alg").and_then(|v| v.as_str()) != Some("HS256") {
        return Err("unexpected algorithm".into());
    }
    let sig = unb64url(sig_b64)?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|e| e.to_string())?;
    mac.update(signing_input.as_bytes());
    mac.verify_slice(&sig).map_err(|_| "bad signature".to_string())?;
    decode_json(payload_b64)
}

/// Returns the `kid` header claim of a token.
pub fn kid(token: &str) -> Result<String, String> {
    let (header_b64, _, _) = split(token)?;
    let header: serde_json::Value = decode_json(header_b64)?;
    header
        .get("kid")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "missing kid".to_string())
}

/// Verifies an RS256 token with an RSA public key given as base64url n/e and
/// returns its payload claims.
pub fn decode_rs256<T: DeserializeOwned>(token: &str, n_b64: &str, e_b64: &str) -> Result<T, String> {
    let (header_b64, payload_b64, sig_b64) = split(token)?;
    let header: serde_json::Value = decode_json(header_b64)?;
    if header.get("alg").and_then(|v| v.as_str()) != Some("RS256") {
        return Err("unexpected algorithm".into());
    }
    let n = BigUint::from_bytes_be(&unb64url(n_b64)?);
    let e = BigUint::from_bytes_be(&unb64url(e_b64)?);
    let key = RsaPublicKey::new(n, e).map_err(|e| e.to_string())?;
    let verifying_key = VerifyingKey::<Sha256>::new(key);
    let sig = Signature::try_from(unb64url(sig_b64)?.as_slice()).map_err(|e| e.to_string())?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    verifying_key
        .verify(signing_input.as_bytes(), &sig)
        .map_err(|_| "bad signature".to_string())?;
    decode_json(payload_b64)
}

/// Signs an RS256 token with a PKCS#8 PEM private key.
pub fn encode_rs256<T: Serialize>(claims: &T, private_key_pem: &str) -> Result<String, String> {
    let key = RsaPrivateKey::from_pkcs8_pem(private_key_pem).map_err(|e| e.to_string())?;
    let signing_key = SigningKey::<Sha256>::new(key);
    let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let payload_bytes = serde_json::to_vec(claims).map_err(|e| e.to_string())?;
    let payload = b64url(&payload_bytes);
    let signing_input = format!("{header}.{payload}");
    let sig = signing_key.sign(signing_input.as_bytes());
    Ok(format!("{signing_input}.{}", b64url(&sig.to_bytes())))
}

/// Signs an ES256 token (Apple APNs provider tokens) with a PKCS#8 PEM key.
pub fn encode_es256<T: Serialize>(claims: &T, kid: &str, private_key_pem: &str) -> Result<String, String> {
    use p256::ecdsa::{signature::Signer, SigningKey};
    use p256::pkcs8::DecodePrivateKey;
    let key = SigningKey::from_pkcs8_pem(private_key_pem).map_err(|e| e.to_string())?;
    let header = b64url(format!(r#"{{"alg":"ES256","kid":"{kid}","typ":"JWT"}}"#).as_bytes());
    let payload_bytes = serde_json::to_vec(claims).map_err(|e| e.to_string())?;
    let payload = b64url(&payload_bytes);
    let signing_input = format!("{header}.{payload}");
    let sig: p256::ecdsa::Signature = key.sign(signing_input.as_bytes());
    Ok(format!("{signing_input}.{}", b64url(&sig.to_bytes())))
}

/// Ensures an `exp` claim, when present, is in the future.
pub fn check_exp(claims: &serde_json::Value) -> Result<(), String> {
    if let Some(exp) = claims.get("exp").and_then(|v| v.as_i64()) {
        if exp <= chrono::Utc::now().timestamp() {
            return Err("token expired".into());
        }
    }
    Ok(())
}
