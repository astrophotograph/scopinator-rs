//! The interoperability key and what a client does with it.
//!
//! A ZWO device that gates its control socket sends a challenge string
//! (`get_verify_str`) and serves the connection once the client returns that
//! string signed (`verify_client`): RSA, PKCS#1 v1.5, SHA-1, base64. The
//! Seestar and the ASIAIR both do this. [`InteropKey`] is the key that signs,
//! and [`sign_challenge`] is the signing. The requests themselves, and what a
//! device does when no key is given, belong to each device's own crate.
//!
//! # Interoperability Notice
//!
//! The [`InteropKey`] and the challenge signing implemented here are used for
//! interoperability purposes under 17 U.S.C. § 1201(f) (the DMCA interoperability
//! exemption), enabling independent programs to interoperate with ZWO devices via
//! the challenge-response authentication their firmware requires. This crate
//! contains no key: each user supplies their own.
//!
//! The legality of key use varies by jurisdiction. You are solely responsible for ensuring
//! compliance with the laws of your region.

use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use rsa::pkcs1v15::SigningKey;
use rsa::{Oaep, RsaPrivateKey};
use sha1::Sha1;
use sha2::Sha256;
use signature::{SignatureEncoding, Signer};

/// Why a key could not be loaded. The text says what was wrong with the PEM.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct KeyError(pub String);

/// A loaded RSA signing key, ready to produce challenge signatures.
///
/// Constructed from a PEM file via [`InteropKey::from_pem`]. Cheap to clone
/// (the inner key is `Arc`-wrapped).
#[derive(Clone)]
pub struct InteropKey(Arc<KeyPair>);

/// The key as the two things it is used for.
struct KeyPair {
    /// Signs the challenge of `verify_client`.
    signing: SigningKey<Sha1>,
    /// Unwraps what a device has encrypted to this key.
    private: RsaPrivateKey,
}

impl std::fmt::Debug for InteropKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InteropKey").finish_non_exhaustive()
    }
}

impl InteropKey {
    /// Load an RSA private key from a PEM string.
    ///
    /// Detects format by header:
    /// - `BEGIN PRIVATE KEY`     → PKCS#8  (standard output of `openssl genpkey`)
    /// - `BEGIN RSA PRIVATE KEY` → PKCS#1  (output of legacy `openssl genrsa`)
    ///
    /// Returns a [`KeyError`] with a descriptive message on failure.
    pub fn from_pem(pem: &str) -> Result<Self, KeyError> {
        let private_key = if pem.contains("BEGIN ENCRYPTED PRIVATE KEY") {
            // Encrypted PKCS#8 — password-protected keys are not supported.
            return Err(KeyError(
                "encrypted PEM keys are not supported — \
                 use an unencrypted key (remove the passphrase with \
                 `openssl pkcs8 -in enc.pem -out plain.pem`)"
                    .to_string(),
            ));
        } else if pem.contains("BEGIN PRIVATE KEY") {
            // PKCS#8 unencrypted
            use rsa::pkcs8::DecodePrivateKey;
            RsaPrivateKey::from_pkcs8_pem(pem)
                .map_err(|e| KeyError(format!("PKCS#8 parse failed: {e}")))?
        } else if pem.contains("BEGIN RSA PRIVATE KEY") {
            // PKCS#1 (traditional RSA key)
            use rsa::pkcs1::DecodeRsaPrivateKey;
            RsaPrivateKey::from_pkcs1_pem(pem)
                .map_err(|e| KeyError(format!("PKCS#1 parse failed: {e}")))?
        } else {
            return Err(KeyError(
                "unrecognized PEM header — expected 'BEGIN PRIVATE KEY' (PKCS#8) \
                 or 'BEGIN RSA PRIVATE KEY' (PKCS#1)"
                    .to_string(),
            ));
        };

        let signing = SigningKey::<Sha1>::new(private_key.clone());
        Ok(Self(Arc::new(KeyPair {
            signing,
            private: private_key,
        })))
    }

    /// Decrypt what a device encrypted to this key with RSA-OAEP (SHA-256)
    /// under `label`. `None` if it does not open: the wrong key, the wrong
    /// label, or damaged data.
    ///
    /// A Seestar on firmware 10.03 hands the client its session secret this
    /// way, in the key envelope of its `verify_client` reply.
    pub fn unwrap_oaep_sha256(&self, label: &str, wrapped: &[u8]) -> Option<Vec<u8>> {
        let padding = Oaep::new_with_label::<Sha256, _>(label);
        self.0.private.decrypt(padding, wrapped).ok()
    }
}

/// Sign a challenge string with RSA PKCS#1 v1.5 over SHA-1 and return the
/// signature in base64: the first parameter of `verify_client`.
pub fn sign_challenge(key: &InteropKey, challenge: &str) -> String {
    let sig: rsa::pkcs1v15::Signature = key.0.signing.sign(challenge.as_bytes());
    BASE64.encode(sig.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    use rand::rngs::OsRng;
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::pkcs1v15::VerifyingKey;
    use rsa::pkcs8::EncodePrivateKey;
    use signature::Verifier;

    /// Generate a 512-bit RSA key for tests (small = fast; not for production use).
    fn make_test_private_key() -> RsaPrivateKey {
        RsaPrivateKey::new(&mut OsRng, 512).unwrap()
    }

    fn key_from_private(private: &RsaPrivateKey) -> InteropKey {
        let pem = private.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        InteropKey::from_pem(pem.as_str()).unwrap()
    }

    #[test]
    fn from_pem_pkcs8_roundtrip() {
        let private_key = make_test_private_key();
        let pem = private_key
            .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
            .unwrap();
        assert!(InteropKey::from_pem(pem.as_str()).is_ok());
    }

    #[test]
    fn from_pem_pkcs1_roundtrip() {
        let private_key = make_test_private_key();
        let pem = private_key
            .to_pkcs1_pem(rsa::pkcs1::LineEnding::LF)
            .unwrap();
        assert!(InteropKey::from_pem(pem.as_str()).is_ok());
    }

    #[test]
    fn from_pem_encrypted_pkcs8_rejected() {
        // Encrypted PKCS#8 header must produce a clear error, not a cryptic parse failure.
        let pem = "-----BEGIN ENCRYPTED PRIVATE KEY-----\ndGVzdA==\n-----END ENCRYPTED PRIVATE KEY-----\n";
        let err = InteropKey::from_pem(pem).unwrap_err();
        assert!(
            err.to_string().contains("encrypted"),
            "error should mention encryption"
        );
    }

    #[test]
    fn from_pem_unrecognized_header() {
        let pem = "-----BEGIN EC PRIVATE KEY-----\ndGVzdA==\n-----END EC PRIVATE KEY-----\n";
        let err = InteropKey::from_pem(pem).unwrap_err();
        assert!(err.to_string().contains("unrecognized PEM header"));
    }

    #[test]
    fn from_pem_empty_input() {
        assert!(InteropKey::from_pem("").is_err());
    }

    #[test]
    fn from_pem_malformed_pkcs8_body() {
        let pem = "-----BEGIN PRIVATE KEY-----\nbm90YWtleQ==\n-----END PRIVATE KEY-----\n";
        let err = InteropKey::from_pem(pem).unwrap_err();
        assert!(err.to_string().contains("PKCS#8 parse failed"));
    }

    #[test]
    fn from_pem_malformed_pkcs1_body() {
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nbm90YWtleQ==\n-----END RSA PRIVATE KEY-----\n";
        let err = InteropKey::from_pem(pem).unwrap_err();
        assert!(err.to_string().contains("PKCS#1 parse failed"));
    }

    /// The signature is what a device checks: PKCS#1 v1.5 over SHA-1 of the
    /// challenge's bytes, verified here with the public half.
    #[test]
    fn a_signed_challenge_verifies_with_the_public_key() {
        let private = make_test_private_key();
        let key = key_from_private(&private);
        let challenge = "a challenge string";

        let signature = BASE64.decode(sign_challenge(&key, challenge)).unwrap();
        let signature = rsa::pkcs1v15::Signature::try_from(signature.as_slice()).unwrap();
        let verifying = VerifyingKey::<Sha1>::new(private.to_public_key());
        assert!(verifying.verify(challenge.as_bytes(), &signature).is_ok());
        assert!(verifying.verify(b"another challenge", &signature).is_err());
    }

    #[test]
    fn a_signature_from_another_key_does_not_verify() {
        let key = key_from_private(&make_test_private_key());
        let other = make_test_private_key();

        let signature = BASE64.decode(sign_challenge(&key, "challenge")).unwrap();
        let signature = rsa::pkcs1v15::Signature::try_from(signature.as_slice()).unwrap();
        let verifying = VerifyingKey::<Sha1>::new(other.to_public_key());
        assert!(verifying.verify(b"challenge", &signature).is_err());
    }

    #[test]
    fn an_empty_challenge_signs_and_verifies() {
        let private = make_test_private_key();
        let key = key_from_private(&private);

        let signature = BASE64.decode(sign_challenge(&key, "")).unwrap();
        let signature = rsa::pkcs1v15::Signature::try_from(signature.as_slice()).unwrap();
        let verifying = VerifyingKey::<Sha1>::new(private.to_public_key());
        assert!(verifying.verify(b"", &signature).is_ok());
    }

    #[test]
    fn signing_is_deterministic() {
        // RSA-PKCS1v15 is deterministic: same key + same input = same output.
        let key = key_from_private(&make_test_private_key());
        assert_eq!(
            sign_challenge(&key, "deterministic-test"),
            sign_challenge(&key, "deterministic-test")
        );
    }

    #[test]
    fn oaep_opens_with_the_right_label_only() {
        // 512 bits cannot hold an OAEP-SHA-256 message; use the size real keys have.
        let private = RsaPrivateKey::new(&mut OsRng, 1024).unwrap();
        let key = key_from_private(&private);
        let secret = b"sixteen byte key";
        let wrapped = private
            .to_public_key()
            .encrypt(
                &mut OsRng,
                Oaep::new_with_label::<Sha256, _>("label"),
                secret,
            )
            .unwrap();

        assert_eq!(
            key.unwrap_oaep_sha256("label", &wrapped).as_deref(),
            Some(&secret[..])
        );
        assert_eq!(key.unwrap_oaep_sha256("other", &wrapped), None);
        assert_eq!(key.unwrap_oaep_sha256("label", &wrapped[1..]), None);
    }
}
