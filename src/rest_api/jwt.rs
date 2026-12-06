//! Sign and validate REST JWTs using HS256 and URL-safe Base64.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

/// Distinguish an expired token from any other invalid token.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TokenError {
    Invalid,
    Expired,
}

/// Sign a JSON claims object using a fixed HS256 header.
pub(super) fn sign(
    key: &[u8],
    claims: &Value,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims)?);
    let message = format!("{header}.{payload}");
    let mut mac = Hmac::<Sha256>::new_from_slice(key)?;
    mac.update(message.as_bytes());
    Ok(format!(
        "{message}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    ))
}

/// Verify a token's signature, fixed algorithm, claims shape, and expiration.
pub(super) fn verify(key: &[u8], token: &str, now: i64) -> Result<Value, TokenError> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(TokenError::Invalid);
    };
    let decoded_header = URL_SAFE_NO_PAD
        .decode(header)
        .map_err(|_| TokenError::Invalid)?;
    let decoded_header: Value =
        serde_json::from_slice(&decoded_header).map_err(|_| TokenError::Invalid)?;
    if decoded_header != json!({"alg": "HS256", "typ": "JWT"}) {
        return Err(TokenError::Invalid);
    }
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| TokenError::Invalid)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| TokenError::Invalid)?;
    mac.update(format!("{header}.{payload}").as_bytes());
    mac.verify_slice(&signature)
        .map_err(|_| TokenError::Invalid)?;
    let payload = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| TokenError::Invalid)?;
    let claims: Value = serde_json::from_slice(&payload).map_err(|_| TokenError::Invalid)?;
    if !claims.is_object() {
        return Err(TokenError::Invalid);
    }
    let expiry = claims
        .get("exp")
        .and_then(Value::as_i64)
        .ok_or(TokenError::Invalid)?;
    if expiry <= now {
        return Err(TokenError::Expired);
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    //! Check JWT verification and rejection of altered or expired tokens.

    use super::*;

    /// Round-trip a signed claim and reject tampering, malformed tokens, and expiry.
    #[test]
    fn round_trip_tampering_and_expiration() {
        let key = [7; 32];
        let claims = json!({"exp": 1000, "user": {"type": "HumanUser", "id": 2}});
        let token = sign(&key, &claims).unwrap();
        assert_eq!(verify(&key, &token, 999), Ok(claims));
        assert_eq!(verify(&key, &token, 1000), Err(TokenError::Expired));
        assert_eq!(verify(&[8; 32], &token, 999), Err(TokenError::Invalid));
        assert_eq!(
            verify(&key, &format!("{token}x"), 999),
            Err(TokenError::Invalid)
        );
        assert_eq!(verify(&key, "not-a-token", 999), Err(TokenError::Invalid));
        let missing_expiry = sign(&key, &json!({"user": {}})).unwrap();
        assert_eq!(verify(&key, &missing_expiry, 999), Err(TokenError::Invalid));
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
        let parts: Vec<_> = token.split('.').collect();
        assert_eq!(
            verify(&key, &format!("{header}.{}.{}", parts[1], parts[2]), 999),
            Err(TokenError::Invalid)
        );
    }
}
