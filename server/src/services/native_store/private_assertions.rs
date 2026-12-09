//! Explicit private-key signing, independent of jsonwebtoken's process provider.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use openssl::{error::ErrorStack, hash::MessageDigest, pkey::PKey, rsa::Padding, sign::Signer};
use ring::signature::RsaKeyPair;
use serde::Serialize;

use crate::services::{ServiceError, ServiceResult};

pub(super) fn google_rs256_assertion(
    header: &Header,
    claims: &impl Serialize,
    private_key_pem: &[u8],
) -> ServiceResult<String> {
    if header.alg != Algorithm::RS256 {
        return Err(ServiceError::Internal(
            "Google service account JWT requires RS256".into(),
        ));
    }
    let invalid_key = |error| {
        ServiceError::Internal(format!(
            "invalid Google service account private key: {error}"
        ))
    };
    // Retain the existing RSA PEM type checks and ring's private-key validation
    // (including its modulus/exponent/CRT constraints). Ring does not sign here.
    EncodingKey::from_rsa_pem(private_key_pem).map_err(|error| invalid_key(error.to_string()))?;
    let parsed = pem::parse(private_key_pem).map_err(|error| invalid_key(error.to_string()))?;
    match parsed.tag() {
        "RSA PRIVATE KEY" => RsaKeyPair::from_der(parsed.contents()),
        "PRIVATE KEY" => RsaKeyPair::from_pkcs8(parsed.contents()),
        _ => {
            return Err(invalid_key(
                "expected an unencrypted RSA private key".into(),
            ))
        }
    }
    .map_err(|error| invalid_key(error.to_string()))?;
    // Never invoke OpenSSL's interactive password callback for encrypted PEMs.
    let key = PKey::private_key_from_pem_callback(private_key_pem, |_| Err(ErrorStack::get()))
        .map_err(|error| invalid_key(error.to_string()))?;
    let signing_error = |error| {
        ServiceError::Internal(format!(
            "failed to sign Google service account JWT: {error}"
        ))
    };
    let mut signer = Signer::new(MessageDigest::sha256(), &key)
        .map_err(|error| signing_error(error.to_string()))?;
    signer
        .set_rsa_padding(Padding::PKCS1)
        .map_err(|error| signing_error(error.to_string()))?;

    // Match jsonwebtoken's compact serialization exactly: serde JSON, URL-safe
    // unpadded Base64, and a signature over the two original encoded segments.
    let protected = serde_json::to_vec(header).map_err(|error| signing_error(error.to_string()))?;
    let payload = serde_json::to_vec(claims).map_err(|error| signing_error(error.to_string()))?;
    let message = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(protected),
        URL_SAFE_NO_PAD.encode(payload)
    );
    signer
        .update(message.as_bytes())
        .map_err(|error| signing_error(error.to_string()))?;
    let signature = signer
        .sign_to_vec()
        .map_err(|error| signing_error(error.to_string()))?;
    Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{decode, decode_header, DecodingKey, Validation};
    use openssl::{
        ec::{EcGroup, EcKey},
        nid::Nid,
        pkey::Private,
        rsa::Rsa,
        symm::Cipher,
    };
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct Claims {
        iss: String,
        scope: String,
        aud: String,
        iat: i64,
        exp: i64,
    }
    fn claims() -> Claims {
        let now = jsonwebtoken::get_current_timestamp() as i64;
        Claims {
            iss: "synthetic@example.invalid".into(),
            scope: "https://www.googleapis.com/auth/androidpublisher".into(),
            aud: "https://oauth2.googleapis.com/token".into(),
            iat: now,
            exp: now + 3600,
        }
    }
    fn key() -> PKey<Private> {
        PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap()
    }
    fn validation() -> Validation {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&["synthetic@example.invalid"]);
        validation.set_audience(&["https://oauth2.googleapis.com/token"]);
        validation
    }

    #[test]
    fn intended_public_key_verifies_original_claims_and_compact_segments() {
        let key = key();
        let claims = claims();
        let header = Header::new(Algorithm::RS256);
        for pem in [
            key.private_key_to_pem_pkcs8().unwrap(),
            key.rsa().unwrap().private_key_to_pem().unwrap(),
        ] {
            let token = google_rs256_assertion(&header, &claims, &pem).unwrap();
            // RSASSA-PKCS1-v1_5 is deterministic: retain the former JWT 9
            // signer as an exact compact-token compatibility check.
            assert_eq!(
                token,
                jsonwebtoken::encode(&header, &claims, &EncodingKey::from_rsa_pem(&pem).unwrap())
                    .unwrap()
            );
            let public = DecodingKey::from_rsa_pem(&key.public_key_to_pem().unwrap()).unwrap();
            assert_eq!(
                decode::<Claims>(&token, &public, &validation())
                    .unwrap()
                    .claims,
                claims
            );
            let segments: Vec<_> = token.split('.').collect();
            assert_eq!(
                segments[0],
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap())
            );
            assert_eq!(
                segments[1],
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
            );
            assert_eq!(decode_header(&token).unwrap().alg, Algorithm::RS256);
            assert_eq!(claims.exp - claims.iat, 3600);
        }
    }

    #[test]
    fn wrong_public_key_and_algorithm_are_refused() {
        let signing = key();
        let other = key();
        let claims = claims();
        let pem = signing.private_key_to_pem_pkcs8().unwrap();
        let token = google_rs256_assertion(&Header::new(Algorithm::RS256), &claims, &pem).unwrap();
        let wrong = DecodingKey::from_rsa_pem(&other.public_key_to_pem().unwrap()).unwrap();
        assert!(decode::<Claims>(&token, &wrong, &validation()).is_err());
        assert!(google_rs256_assertion(&Header::new(Algorithm::HS256), &claims, &pem).is_err());
        let wrong_algorithm = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(&[17; 32]),
        )
        .unwrap();
        let intended = DecodingKey::from_rsa_pem(&signing.public_key_to_pem().unwrap()).unwrap();
        assert!(decode::<Claims>(&wrong_algorithm, &intended, &validation()).is_err());
    }

    #[test]
    fn malformed_public_ec_and_weak_private_keys_are_refused() {
        let header = Header::new(Algorithm::RS256);
        let claims = claims();
        let rsa = key();
        let ec = PKey::from_ec_key(
            EcKey::generate(&EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()).unwrap(),
        )
        .unwrap();
        let weak = Rsa::generate(1024).unwrap();
        for pem in [
            b"not a private key".to_vec(),
            rsa.public_key_to_pem().unwrap(),
            ec.private_key_to_pem_pkcs8().unwrap(),
            weak.private_key_to_pem().unwrap(),
            rsa.private_key_to_pem_pkcs8_passphrase(Cipher::aes_256_cbc(), b"synthetic-only")
                .unwrap(),
        ] {
            assert!(google_rs256_assertion(&header, &claims, &pem).is_err());
            assert!(EncodingKey::from_rsa_pem(&pem)
                .and_then(|key| jsonwebtoken::encode(&header, &claims, &key))
                .is_err());
        }
    }
}
