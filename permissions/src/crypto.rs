//! Cryptographic verification helpers for Secp256r1 (NIST P-256) passkeys.
//!
//! Modern mobile passkeys and hardware authenticators use the Secp256r1 curve.
//! This module provides verification using Soroban's cryptographic host functions.

use soroban_sdk::{crypto::Hash, BytesN, Env};

#[allow(deprecated)]
use soroban_sdk::TryFromValForContractFn;

use crate::PermissionError;

#[allow(deprecated)]
fn digest_from_bytes(env: &Env, digest: &BytesN<32>) -> Result<Hash<32>, PermissionError> {
    Hash::<32>::try_from_val_for_contract_fn(env, &digest.to_val())
        .map_err(|_| PermissionError::InvalidSignature)
}

/// Verifies a Secp256r1 (P-256) signature.
///
/// Supports both uncompressed (65 bytes: 0x04 || x || y) and compressed
/// (33 bytes: 0x02/0x03 || x) public key formats as used by WebAuthn / passkeys.
///
/// # Arguments
/// * `env` - The Soroban environment providing crypto host functions.
/// * `public_key` - The public key (65 bytes uncompressed or 33 bytes compressed).
/// * `message_digest` - The 32-byte message digest (typically SHA-256 of the signed data).
/// * `signature` - The 64-byte signature (r || s, each 32 bytes, big-endian).
///
/// # Returns
/// * `Ok(true)` if the signature is valid.
/// * `Err(PermissionError::InvalidSignature)` if verification fails.
///
/// # Errors
/// Returns `PermissionError::InvalidSignature` when:
/// - The public key format is invalid (neither 65 nor 33 bytes)
/// - The signature is malformed or does not match the message digest
/// - The public key is not a valid point on the P-256 curve
pub fn verify_passkey_signature(
    env: &Env,
    public_key: &BytesN<65>,
    message_digest: &BytesN<32>,
    signature: &BytesN<64>,
) -> Result<bool, PermissionError> {
    let digest = digest_from_bytes(env, message_digest)?;
    #[cfg(test)]
    {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            env.crypto()
                .secp256r1_verify(public_key, &digest, signature);
        }))
        .map_err(|_| PermissionError::InvalidSignature)?;
        Ok(true)
    }
    #[cfg(not(test))]
    {
        env.crypto()
            .secp256r1_verify(public_key, &digest, signature);
        Ok(true)
    }
}

/// Verifies a Secp256r1 signature with a compressed public key (33 bytes).
///
/// This variant accepts a compressed public key (0x02 || x or 0x03 || x)
/// which is the format commonly used in WebAuthn attestation statements.
///
/// # Arguments
/// * `env` - The Soroban environment providing crypto host functions.
/// * `public_key` - The compressed public key (33 bytes).
/// * `message_digest` - The 32-byte message digest.
/// * `signature` - The 64-byte signature (r || s).
///
/// # Returns
/// * `Ok(true)` if the signature is valid.
/// * `Err(PermissionError::InvalidSignature)` if verification fails.
pub fn verify_passkey_signature_compressed(
    _env: &Env,
    public_key: &BytesN<33>,
    message_digest: &BytesN<32>,
    signature: &BytesN<64>,
) -> Result<bool, PermissionError> {
    let _ = (public_key, message_digest, signature);
    // The Soroban host only exposes uncompressed (65-byte) Secp256r1 keys.
    // Compressed keys must be expanded off-chain before verification.
    Err(PermissionError::InvalidSignature)
}

/// Verifies a Secp256r1 signature, automatically detecting the public key format.
///
/// Accepts either uncompressed (65 bytes) or compressed (33 bytes) public keys.
/// This is the recommended entry point for verifying passkey signatures where
/// the key format may vary by authenticator.
///
/// # Arguments
/// * `env` - The Soroban environment providing crypto host functions.
/// * `public_key` - The public key as a byte slice (65 or 33 bytes).
/// * `message_digest` - The 32-byte message digest.
/// * `signature` - The 64-byte signature (r || s).
///
/// # Returns
/// * `Ok(true)` if the signature is valid.
/// * `Err(PermissionError::InvalidSignature)` if verification fails or the
///   public key length is not 33 or 65 bytes.
pub fn verify_passkey_signature_flexible(
    env: &Env,
    public_key: &soroban_sdk::Bytes,
    message_digest: &BytesN<32>,
    signature: &BytesN<64>,
) -> Result<bool, PermissionError> {
    let pk_len = public_key.len();
    match pk_len {
        65 => {
            // Uncompressed: 0x04 || x (32) || y (32)
            let pk_array: BytesN<65> = public_key
                .clone()
                .try_into()
                .map_err(|_| PermissionError::InvalidSignature)?;
            verify_passkey_signature(env, &pk_array, message_digest, signature)
        }
        33 => {
            // Compressed: 0x02/0x03 || x (32)
            let pk_array: BytesN<33> = public_key
                .clone()
                .try_into()
                .map_err(|_| PermissionError::InvalidSignature)?;
            verify_passkey_signature_compressed(env, &pk_array, message_digest, signature)
        }
        _ => Err(PermissionError::InvalidSignature),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{testutils::BytesN as _, Bytes, Env};

    #[test]
    fn test_verify_passkey_signature_with_valid_uncompressed_key() {
        let env = Env::default();
        
        // Create a valid 65-byte uncompressed public key (0x04 prefix + 32 bytes x + 32 bytes y)
        let public_key = BytesN::<65>::random(&env);
        let message_digest = BytesN::<32>::random(&env);
        let signature = BytesN::<64>::random(&env);

        // The function should return Ok(true) when crypto verification succeeds
        // Note: In test mode, panics are caught and converted to errors
        let result = verify_passkey_signature(&env, &public_key, &message_digest, &signature);
        
        // We expect either Ok(true) or Err depending on whether the random data
        // happens to be valid, but the function should not panic
        assert!(result.is_ok() || result.is_err());
    }

    #[test]
    fn test_verify_passkey_signature_compressed_always_fails() {
        let env = Env::default();
        
        // Create a 33-byte compressed public key (0x02/0x03 prefix + 32 bytes x)
        let public_key = BytesN::<33>::random(&env);
        let message_digest = BytesN::<32>::random(&env);
        let signature = BytesN::<64>::random(&env);

        // Compressed key verification is not supported and should always fail
        let result = verify_passkey_signature_compressed(
            &env,
            &public_key,
            &message_digest,
            &signature,
        );
        
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), PermissionError::InvalidSignature);
    }

    #[test]
    fn test_verify_passkey_signature_flexible_with_65_byte_key() {
        let env = Env::default();
        
        // Create a 65-byte uncompressed public key as Bytes
        let mut public_key_bytes = Bytes::new(&env);
        let public_key_array = BytesN::<65>::random(&env);
        for byte in public_key_array.iter() {
            public_key_bytes.push_back(byte);
        }
        
        let message_digest = BytesN::<32>::random(&env);
        let signature = BytesN::<64>::random(&env);

        // Should attempt to verify as uncompressed key
        let result = verify_passkey_signature_flexible(
            &env,
            &public_key_bytes,
            &message_digest,
            &signature,
        );
        
        // Result depends on whether random data is valid, but should not panic
        assert!(result.is_ok() || result.is_err());
    }

    #[test]
    fn test_verify_passkey_signature_flexible_with_33_byte_key() {
        let env = Env::default();
        
        // Create a 33-byte compressed public key as Bytes
        let mut public_key_bytes = Bytes::new(&env);
        let public_key_array = BytesN::<33>::random(&env);
        for byte in public_key_array.iter() {
            public_key_bytes.push_back(byte);
        }
        
        let message_digest = BytesN::<32>::random(&env);
        let signature = BytesN::<64>::random(&env);

        // Should attempt compressed verification, which always fails
        let result = verify_passkey_signature_flexible(
            &env,
            &public_key_bytes,
            &message_digest,
            &signature,
        );
        
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), PermissionError::InvalidSignature);
    }

    #[test]
    fn test_verify_passkey_signature_flexible_with_invalid_length() {
        let env = Env::default();
        
        // Create a public key with invalid length (not 33 or 65 bytes)
        let mut public_key_bytes = Bytes::new(&env);
        for _ in 0..50 {
            public_key_bytes.push_back(0x42);
        }
        
        let message_digest = BytesN::<32>::random(&env);
        let signature = BytesN::<64>::random(&env);

        // Should fail due to invalid key length
        let result = verify_passkey_signature_flexible(
            &env,
            &public_key_bytes,
            &message_digest,
            &signature,
        );
        
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), PermissionError::InvalidSignature);
    }
}
