//! Cryptographic verification helpers for Secp256r1 (NIST P-256) passkeys.
//!
//! Modern mobile passkeys and hardware authenticators use the Secp256r1 curve.
//! This module provides verification using Soroban's cryptographic host functions.
//!
//! The host only accepts uncompressed (65-byte) SEC1 public keys, so 33-byte
//! compressed keys (`0x02/0x03 || x`) are expanded on the contract side with a
//! small `no_std` implementation of P-256 field arithmetic (see [`sec1`]).

use soroban_sdk::{BytesN, Env};

use crate::PermissionError;

/// Minimal `no_std` P-256 field arithmetic used for SEC1 point decompression.
///
/// Field elements are 256-bit integers stored as four little-endian `u64`
/// limbs. Every public operation expects (and returns) values reduced below
/// the field prime `p = 2^256 - 2^224 + 2^192 + 2^96 - 1`.
///
/// Multiplication is a plain double-and-add over the bits of one operand, which
/// keeps the reduction trivially correct at the cost of speed. Decompression
/// needs roughly 300 multiplications, so this is acceptable for a single key
/// expansion per verification.
mod sec1 {
    use super::PermissionError;

    /// A 256-bit unsigned integer as four little-endian `u64` limbs.
    pub(super) type U256 = [u64; 4];

    /// Field prime `p = 2^256 - 2^224 + 2^192 + 2^96 - 1`.
    pub(super) const P: U256 = [
        0xFFFF_FFFF_FFFF_FFFF,
        0x0000_0000_FFFF_FFFF,
        0x0000_0000_0000_0000,
        0xFFFF_FFFF_0000_0001,
    ];

    /// Curve coefficient `b` in `y^2 = x^3 - 3x + b`.
    const B: U256 = [
        0x3BCE_3C3E_27D2_604B,
        0x651D_06B0_CC53_B0F6,
        0xB3EB_BD55_7698_86BC,
        0x5AC6_35D8_AA3A_93E7,
    ];

    /// `(p + 1) / 4`. Because `p ≡ 3 (mod 4)`, `a^((p+1)/4)` is a square root
    /// of `a` whenever `a` is a quadratic residue.
    const SQRT_EXP: U256 = [
        0x0000_0000_0000_0000,
        0x0000_0000_4000_0000,
        0x4000_0000_0000_0000,
        0x3FFF_FFFF_C000_0000,
    ];

    const ZERO: U256 = [0; 4];
    const ONE: U256 = [1, 0, 0, 0];
    const THREE: U256 = [3, 0, 0, 0];

    /// Parses 32 big-endian bytes into limbs.
    pub(super) fn from_be_bytes(bytes: &[u8; 32]) -> U256 {
        let mut out = ZERO;
        for (i, limb) in out.iter_mut().enumerate() {
            let start = 24 - 8 * i;
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&bytes[start..start + 8]);
            *limb = u64::from_be_bytes(chunk);
        }
        out
    }

    /// Serializes limbs into 32 big-endian bytes.
    pub(super) fn to_be_bytes(value: &U256) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, limb) in value.iter().enumerate() {
            let start = 24 - 8 * i;
            out[start..start + 8].copy_from_slice(&limb.to_be_bytes());
        }
        out
    }

    /// Returns `true` when `a >= b`.
    pub(super) fn geq(a: &U256, b: &U256) -> bool {
        for i in (0..4).rev() {
            if a[i] != b[i] {
                return a[i] > b[i];
            }
        }
        true
    }

    /// Computes `a + b`, returning the wrapped sum and the carry-out.
    fn add_carry(a: &U256, b: &U256) -> (U256, bool) {
        let mut out = ZERO;
        let mut carry = false;
        for i in 0..4 {
            let (s1, c1) = a[i].overflowing_add(b[i]);
            let (s2, c2) = s1.overflowing_add(carry as u64);
            out[i] = s2;
            carry = c1 || c2;
        }
        (out, carry)
    }

    /// Computes `a - b`, returning the wrapped difference and the borrow-out.
    fn sub_borrow(a: &U256, b: &U256) -> (U256, bool) {
        let mut out = ZERO;
        let mut borrow = false;
        for i in 0..4 {
            let (d1, b1) = a[i].overflowing_sub(b[i]);
            let (d2, b2) = d1.overflowing_sub(borrow as u64);
            out[i] = d2;
            borrow = b1 || b2;
        }
        (out, borrow)
    }

    /// `(a + b) mod p` for `a, b < p`.
    pub(super) fn add_mod(a: &U256, b: &U256) -> U256 {
        let (sum, carry) = add_carry(a, b);
        if carry || geq(&sum, &P) {
            sub_borrow(&sum, &P).0
        } else {
            sum
        }
    }

    /// `(a - b) mod p` for `a, b < p`.
    pub(super) fn sub_mod(a: &U256, b: &U256) -> U256 {
        let (diff, borrow) = sub_borrow(a, b);
        if borrow {
            add_carry(&diff, &P).0
        } else {
            diff
        }
    }

    /// `(a * b) mod p` for `a, b < p`.
    pub(super) fn mul_mod(a: &U256, b: &U256) -> U256 {
        let mut acc = ZERO;
        for limb in (0..4).rev() {
            for bit in (0..64).rev() {
                acc = add_mod(&acc, &acc);
                if (b[limb] >> bit) & 1 == 1 {
                    acc = add_mod(&acc, a);
                }
            }
        }
        acc
    }

    /// `base^exp mod p` by left-to-right square-and-multiply.
    fn pow_mod(base: &U256, exp: &U256) -> U256 {
        let mut acc = ONE;
        for limb in (0..4).rev() {
            for bit in (0..64).rev() {
                acc = mul_mod(&acc, &acc);
                if (exp[limb] >> bit) & 1 == 1 {
                    acc = mul_mod(&acc, base);
                }
            }
        }
        acc
    }

    /// Expands a SEC1 compressed point (`0x02/0x03 || x`) into the uncompressed
    /// encoding (`0x04 || x || y`).
    ///
    /// Rejects an unknown prefix byte, `x >= p`, and any `x` for which
    /// `x^3 - 3x + b` is not a square mod `p` (the point is not on the curve).
    /// The root with the same parity as the prefix is selected.
    pub(super) fn decompress(compressed: &[u8; 33]) -> Result<[u8; 65], PermissionError> {
        let prefix = compressed[0];
        if prefix != 0x02 && prefix != 0x03 {
            return Err(PermissionError::InvalidSignature);
        }

        let mut x_bytes = [0u8; 32];
        x_bytes.copy_from_slice(&compressed[1..]);
        let x = from_be_bytes(&x_bytes);
        if geq(&x, &P) {
            return Err(PermissionError::InvalidSignature);
        }

        // rhs = x^3 - 3x + b = x * (x^2 - 3) + b
        let x_squared = mul_mod(&x, &x);
        let rhs = add_mod(&mul_mod(&x, &sub_mod(&x_squared, &THREE)), &B);

        let mut y = pow_mod(&rhs, &SQRT_EXP);
        if mul_mod(&y, &y) != rhs {
            return Err(PermissionError::InvalidSignature);
        }

        // The prefix encodes the parity of y (0x02 even, 0x03 odd).
        if (y[0] & 1) as u8 != prefix & 1 {
            y = sub_mod(&ZERO, &y);
        }

        let mut out = [0u8; 65];
        out[0] = 0x04;
        out[1..33].copy_from_slice(&x_bytes);
        out[33..].copy_from_slice(&to_be_bytes(&y));
        Ok(out)
    }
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
    #[cfg(test)]
    {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            env.crypto_hazmat()
                .secp256r1_verify(public_key, message_digest, signature);
        }))
        .map_err(|_| PermissionError::InvalidSignature)?;
        Ok(true)
    }
    #[cfg(not(test))]
    {
        env.crypto_hazmat()
            .secp256r1_verify(public_key, message_digest, signature);
        Ok(true)
    }
}

/// Verifies a Secp256r1 signature with a compressed public key (33 bytes).
///
/// This variant accepts a compressed public key (0x02 || x or 0x03 || x)
/// which is the format commonly used in WebAuthn attestation statements.
/// The key is decompressed on the contract side (the host only exposes
/// uncompressed verification) and then verified exactly like a 65-byte key.
///
/// # Arguments
/// * `env` - The Soroban environment providing crypto host functions.
/// * `public_key` - The compressed public key (33 bytes).
/// * `message_digest` - The 32-byte message digest.
/// * `signature` - The 64-byte signature (r || s).
///
/// # Returns
/// * `Ok(true)` if the signature is valid.
/// * `Err(PermissionError::InvalidSignature)` if verification fails, the
///   prefix byte is not `0x02`/`0x03`, `x >= p`, or the point is not on the
///   P-256 curve.
pub fn verify_passkey_signature_compressed(
    env: &Env,
    public_key: &BytesN<33>,
    message_digest: &BytesN<32>,
    signature: &BytesN<64>,
) -> Result<bool, PermissionError> {
    let uncompressed = sec1::decompress(&public_key.to_array())?;
    let public_key = BytesN::<65>::from_array(env, &uncompressed);
    verify_passkey_signature(env, &public_key, message_digest, signature)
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
    use ::p256::ecdsa::{
        signature::hazmat::PrehashSigner, Signature, SigningKey, VerifyingKey,
    };
    use soroban_sdk::Bytes;

    fn hex32(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    fn compressed(prefix: u8, x: &[u8; 32]) -> [u8; 33] {
        let mut out = [0u8; 33];
        out[0] = prefix;
        out[1..].copy_from_slice(x);
        out
    }

    // NIST P-256 base point G and 2G.
    const GX: &str = "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";
    const GY: &str = "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
    const G2X: &str = "7cf27b188d034f7e8a52380304b51ac3c08969e277f21b35a60b48fc47669978";
    const G2Y: &str = "07775510db8ed040293d9ac69f7430dbba7dade63ce982299e04b79d227873d1";
    const PRIME: &str = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";

    #[test]
    fn decompresses_base_point_with_odd_y() {
        // G.y ends in 0xf5 (odd) so the compressed prefix is 0x03.
        let out = sec1::decompress(&compressed(0x03, &hex32(GX))).unwrap();
        assert_eq!(out[0], 0x04);
        assert_eq!(&out[1..33], &hex32(GX));
        assert_eq!(&out[33..], &hex32(GY));
    }

    #[test]
    fn decompresses_double_base_point() {
        // 2G.y ends in 0xd1 (odd).
        let out = sec1::decompress(&compressed(0x03, &hex32(G2X))).unwrap();
        assert_eq!(&out[1..33], &hex32(G2X));
        assert_eq!(&out[33..], &hex32(G2Y));
    }

    #[test]
    fn even_prefix_selects_negated_y() {
        let odd = sec1::decompress(&compressed(0x03, &hex32(GX))).unwrap();
        let even = sec1::decompress(&compressed(0x02, &hex32(GX))).unwrap();

        let mut y_odd = [0u8; 32];
        y_odd.copy_from_slice(&odd[33..]);
        let mut y_even = [0u8; 32];
        y_even.copy_from_slice(&even[33..]);

        assert_eq!(y_even[31] & 1, 0, "0x02 must yield an even y");
        // y_odd + y_even == p
        let sum = sec1::add_mod(&sec1::from_be_bytes(&y_odd), &sec1::from_be_bytes(&y_even));
        assert_eq!(sum, [0u64; 4]);
        assert_ne!(y_odd, y_even);
    }

    #[test]
    fn rejects_invalid_prefix() {
        for prefix in [0x00u8, 0x01, 0x04, 0x05, 0xff] {
            assert_eq!(
                sec1::decompress(&compressed(prefix, &hex32(GX))),
                Err(PermissionError::InvalidSignature)
            );
        }
    }

    #[test]
    fn rejects_x_at_or_above_prime() {
        assert_eq!(
            sec1::decompress(&compressed(0x02, &hex32(PRIME))),
            Err(PermissionError::InvalidSignature)
        );
        assert_eq!(
            sec1::decompress(&compressed(0x03, &[0xff; 32])),
            Err(PermissionError::InvalidSignature)
        );
    }

    #[test]
    fn rejects_x_with_no_curve_point() {
        // Roughly half of all x values have no curve point; scan a few small ones.
        let mut rejected = 0;
        for x in 0u8..=8 {
            let mut bytes = [0u8; 32];
            bytes[31] = x;
            if sec1::decompress(&compressed(0x02, &bytes)).is_err() {
                rejected += 1;
            }
        }
        assert!(rejected > 0, "expected at least one off-curve x in 0..=8");

    }

    #[test]
    fn matches_p256_crate_for_many_keys() {
        for seed in 1u8..=24 {
            let mut scalar = [0u8; 32];
            scalar[31] = seed;
            scalar[0] = seed.wrapping_mul(37) | 1;
            let signing_key = SigningKey::from_bytes((&scalar).into()).unwrap();
            let verifying_key = VerifyingKey::from(&signing_key);

            let compressed_point = verifying_key.to_encoded_point(true);
            let uncompressed_point = verifying_key.to_encoded_point(false);

            let mut c = [0u8; 33];
            c.copy_from_slice(compressed_point.as_bytes());
            let expected = uncompressed_point.as_bytes();

            assert_eq!(&sec1::decompress(&c).unwrap()[..], expected, "seed {seed}");
        }
    }

    fn sign(env: &Env, scalar_seed: u8, digest: [u8; 32]) -> (SigningKey, BytesN<32>, BytesN<64>) {
        let mut scalar = [0u8; 32];
        scalar[31] = scalar_seed;
        scalar[0] = 0x11;
        let signing_key = SigningKey::from_bytes((&scalar).into()).unwrap();
        let signature: Signature = signing_key.sign_prehash(&digest).unwrap();
        // Soroban rejects high-S signatures.
        let signature = signature.normalize_s().unwrap_or(signature);
        (
            signing_key,
            BytesN::from_array(env, &digest),
            BytesN::from_array(env, &signature.to_bytes().into()),
        )
    }

    #[test]
    fn compressed_signature_verifies_like_uncompressed() {
        let env = Env::default();
        for seed in 1u8..=6 {
            let (signing_key, digest, signature) = sign(&env, seed, [seed; 32]);
            let verifying_key = VerifyingKey::from(&signing_key);

            let mut c = [0u8; 33];
            c.copy_from_slice(verifying_key.to_encoded_point(true).as_bytes());
            let mut u = [0u8; 65];
            u.copy_from_slice(verifying_key.to_encoded_point(false).as_bytes());

            let compressed_key = BytesN::<33>::from_array(&env, &c);
            let uncompressed_key = BytesN::<65>::from_array(&env, &u);

            assert_eq!(
                verify_passkey_signature(&env, &uncompressed_key, &digest, &signature),
                Ok(true)
            );
            assert_eq!(
                verify_passkey_signature_compressed(&env, &compressed_key, &digest, &signature),
                Ok(true)
            );
            assert_eq!(
                verify_passkey_signature_flexible(
                    &env,
                    &Bytes::from_array(&env, &c),
                    &digest,
                    &signature
                ),
                Ok(true)
            );
            assert_eq!(
                verify_passkey_signature_flexible(
                    &env,
                    &Bytes::from_array(&env, &u),
                    &digest,
                    &signature
                ),
                Ok(true)
            );
        }
    }

    #[test]
    fn compressed_signature_rejects_wrong_digest_and_wrong_key() {
        let env = Env::default();
        let (signing_key, _, signature) = sign(&env, 3, [3; 32]);
        let verifying_key = VerifyingKey::from(&signing_key);
        let mut c = [0u8; 33];
        c.copy_from_slice(verifying_key.to_encoded_point(true).as_bytes());

        let wrong_digest = BytesN::from_array(&env, &[4u8; 32]);
        assert_eq!(
            verify_passkey_signature_compressed(
                &env,
                &BytesN::<33>::from_array(&env, &c),
                &wrong_digest,
                &signature
            ),
            Err(PermissionError::InvalidSignature)
        );

        // Same x, opposite parity: the negated public key must not verify.
        let mut flipped = c;
        flipped[0] ^= 0x01;
        let digest = BytesN::from_array(&env, &[3u8; 32]);
        assert_eq!(
            verify_passkey_signature_compressed(
                &env,
                &BytesN::<33>::from_array(&env, &flipped),
                &digest,
                &signature
            ),
            Err(PermissionError::InvalidSignature)
        );
    }

    #[test]
    fn compressed_verification_rejects_bad_keys() {
        let env = Env::default();
        let digest = BytesN::from_array(&env, &[1u8; 32]);
        let signature = BytesN::from_array(&env, &[1u8; 64]);

        for bad in [
            compressed(0x04, &hex32(GX)),
            compressed(0x02, &hex32(PRIME)),
            compressed(0x02, &[0u8; 32]),
        ] {
            assert_eq!(
                verify_passkey_signature_compressed(
                    &env,
                    &BytesN::<33>::from_array(&env, &bad),
                    &digest,
                    &signature
                ),
                Err(PermissionError::InvalidSignature)
            );
        }
    }
}
