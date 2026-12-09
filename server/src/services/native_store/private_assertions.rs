//! Explicit private-key signing, independent of jsonwebtoken's process provider.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use openssl::{
    ecdsa::EcdsaSig, error::ErrorStack, hash::MessageDigest, nid::Nid, pkey::PKey, rsa::Padding,
    sign::Signer,
};
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, RsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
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

pub(super) fn apple_es256_assertion(
    header: &Header,
    claims: &impl Serialize,
    private_key_pem: &[u8],
) -> ServiceResult<String> {
    if header.alg != Algorithm::ES256 {
        return Err(ServiceError::Internal(
            "Apple auth JWT requires ES256".into(),
        ));
    }
    let invalid_key = |error| ServiceError::Internal(format!("invalid Apple private key: {error}"));
    // Preserve JWT 9's EC PEM classification and ring's PKCS#8 v1 checks:
    // named P-256 curve, embedded public key, and matching private/public keys.
    EncodingKey::from_ec_pem(private_key_pem).map_err(|error| invalid_key(error.to_string()))?;
    let parsed = pem::parse(private_key_pem).map_err(|error| invalid_key(error.to_string()))?;
    EcdsaKeyPair::from_pkcs8(
        &ECDSA_P256_SHA256_FIXED_SIGNING,
        parsed.contents(),
        &SystemRandom::new(),
    )
    .map_err(|error| invalid_key(error.to_string()))?;
    let key = PKey::private_key_from_pem_callback(private_key_pem, |_| Err(ErrorStack::get()))
        .map_err(|error| invalid_key(error.to_string()))?;
    let ec = key
        .ec_key()
        .map_err(|error| invalid_key(error.to_string()))?;
    if ec.group().curve_name() != Some(Nid::X9_62_PRIME256V1) {
        return Err(invalid_key("expected named P-256 curve".to_string()));
    }
    ec.check_key()
        .map_err(|error| invalid_key(error.to_string()))?;
    let signing_error =
        |error| ServiceError::Internal(format!("failed to sign Apple auth token: {error}"));
    let protected = serde_json::to_vec(header).map_err(|error| signing_error(error.to_string()))?;
    let payload = serde_json::to_vec(claims).map_err(|error| signing_error(error.to_string()))?;
    let message = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(protected),
        URL_SAFE_NO_PAD.encode(payload)
    );
    let mut signer = Signer::new(MessageDigest::sha256(), &key)
        .map_err(|error| signing_error(error.to_string()))?;
    signer
        .update(message.as_bytes())
        .map_err(|error| signing_error(error.to_string()))?;
    let signature = signer
        .sign_to_vec()
        .map_err(|error| signing_error(error.to_string()))?;
    let signature = es256_der_to_jose(&signature)?;
    Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

fn es256_der_to_jose(der: &[u8]) -> ServiceResult<[u8; 64]> {
    let invalid = || ServiceError::Internal("invalid Apple ES256 signature encoding".into());
    let signature = EcdsaSig::from_der(der).map_err(|_| invalid())?;
    // Reject noncanonical/trailing DER and invalid unsigned components instead
    // of truncating, wrapping, or substituting a fallback signature.
    if signature.to_der().map_err(|_| invalid())? != der {
        return Err(invalid());
    }
    let mut raw = [0; 64];
    for (component, output) in [signature.r(), signature.s()]
        .into_iter()
        .zip(raw.as_chunks_mut::<32>().0)
    {
        if component.is_negative() || component.num_bits() == 0 || component.num_bits() > 256 {
            return Err(invalid());
        }
        let padded = component.to_vec_padded(32).map_err(|_| invalid())?;
        output.copy_from_slice(&padded);
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{decode, decode_header, DecodingKey, Validation};
    use openssl::{
        bn::BigNum,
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
        let rsa = self::key();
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

    fn apple_key(curve: Nid) -> PKey<Private> {
        PKey::from_ec_key(EcKey::generate(&EcGroup::from_curve_name(curve).unwrap()).unwrap())
            .unwrap()
    }

    #[test]
    fn apple_es256_verifies_with_intended_public_key_and_preserves_segments() {
        let key = apple_key(Nid::X9_62_PRIME256V1);
        let pem = key.private_key_to_pem_pkcs8().unwrap();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some("synthetic-apple-key-id".into());
        let claims = claims();
        let token = apple_es256_assertion(&header, &claims, &pem).unwrap();
        let public = DecodingKey::from_ec_pem(&key.public_key_to_pem().unwrap()).unwrap();
        let mut validation = validation();
        validation.algorithms = vec![Algorithm::ES256];
        assert_eq!(
            decode::<Claims>(&token, &public, &validation)
                .unwrap()
                .claims,
            claims
        );
        let legacy =
            jsonwebtoken::encode(&header, &claims, &EncodingKey::from_ec_pem(&pem).unwrap())
                .unwrap();
        assert_eq!(
            decode::<Claims>(&legacy, &public, &validation)
                .unwrap()
                .claims,
            claims
        );
        // ECDSA signatures are randomized; only the original signing input
        // must be byte-identical, and each signature must independently verify.
        let segments: Vec<_> = token.split('.').collect();
        let legacy_segments: Vec<_> = legacy.split('.').collect();
        assert_eq!(&segments[..2], &legacy_segments[..2]);
        assert_eq!(URL_SAFE_NO_PAD.decode(segments[2]).unwrap().len(), 64);
        assert_eq!(decode_header(&token).unwrap().kid, header.kid);
        let wrong = apple_key(Nid::X9_62_PRIME256V1);
        let wrong = DecodingKey::from_ec_pem(&wrong.public_key_to_pem().unwrap()).unwrap();
        assert!(decode::<Claims>(&token, &wrong, &validation).is_err());
        validation.algorithms = vec![Algorithm::ES384];
        assert!(decode::<Claims>(&token, &public, &validation).is_err());
        assert!(apple_es256_assertion(&Header::new(Algorithm::ES384), &claims, &pem).is_err());
    }

    #[test]
    fn apple_wrong_curve_sec1_public_encrypted_and_malformed_keys_are_refused() {
        let key = apple_key(Nid::X9_62_PRIME256V1);
        let other_curve = apple_key(Nid::SECP384R1);
        let rsa = self::key();
        let claims = claims();
        let header = Header::new(Algorithm::ES256);
        for pem in [
            other_curve.private_key_to_pem_pkcs8().unwrap(),
            key.ec_key().unwrap().private_key_to_pem().unwrap(),
            key.public_key_to_pem().unwrap(),
            rsa.private_key_to_pem_pkcs8().unwrap(),
            key.private_key_to_pem_pkcs8_passphrase(Cipher::aes_256_cbc(), b"synthetic-only")
                .unwrap(),
            b"not a private key".to_vec(),
        ] {
            assert!(apple_es256_assertion(&header, &claims, &pem).is_err());
            assert!(EncodingKey::from_ec_pem(&pem)
                .and_then(|key| jsonwebtoken::encode(&header, &claims, &key))
                .is_err());
        }
    }

    #[test]
    fn apple_jose_conversion_zero_pads_and_rejects_invalid_components_or_der() {
        let der = EcdsaSig::from_private_components(
            BigNum::from_u32(1).unwrap(),
            BigNum::from_u32(128).unwrap(),
        )
        .unwrap()
        .to_der()
        .unwrap();
        let raw = es256_der_to_jose(&der).unwrap();
        assert_eq!(&raw[..31], &[0; 31]);
        assert_eq!(raw[31], 1);
        assert_eq!(&raw[32..63], &[0; 31]);
        assert_eq!(raw[63], 128);
        for r in [
            BigNum::from_u32(0).unwrap(),
            BigNum::from_hex_str(&format!("1{}", "0".repeat(64))).unwrap(),
        ] {
            for (r, s) in [
                (r.to_owned().unwrap(), BigNum::from_u32(1).unwrap()),
                (BigNum::from_u32(1).unwrap(), r),
            ] {
                let der = EcdsaSig::from_private_components(r, s)
                    .unwrap()
                    .to_der()
                    .unwrap();
                assert!(es256_der_to_jose(&der).is_err());
            }
        }
        // OpenSSL deliberately refuses to serialize negative ECDSA components.
        // Supply their explicit DER encodings to the production refusal path.
        for negative in [
            [0x30, 0x06, 0x02, 0x01, 0xff, 0x02, 0x01, 0x01],
            [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0xff],
        ] {
            assert!(es256_der_to_jose(&negative).is_err());
        }
        let mut trailing = der;
        trailing.push(0);
        assert!(es256_der_to_jose(&trailing).is_err());
        assert!(es256_der_to_jose(b"malformed DER").is_err());
    }
}
