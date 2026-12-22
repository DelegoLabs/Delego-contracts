//! Automated dispute resolution precedent registry.
//!
//! Stores reason-code rules mapping exact attested carrier statuses to
//! automatable verdicts (`RefundBuyer` / `ReleaseToMerchant`). Signed carrier
//! attestations are verified with Ed25519 against registered carrier public
//! keys; unmapped or mismatched disputes escalate to human arbitration.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, panic_with_error, symbol_short,
    xdr::ToXdr, Address, Bytes, BytesN, Env, Map, Symbol,
};

use crate::{PERSISTENT_BUMP_AMOUNT, PERSISTENT_BUMP_THRESHOLD};

/// The verdict that a precedent rule can produce.
/// Only the two automatable outcomes are represented here; anything
/// that requires judgment falls back to human arbitration.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DisputeVerdict {
    /// Refund the buyer.
    RefundBuyer,
    /// Release escrowed funds to the merchant.
    ReleaseToMerchant,
}

/// A single precedent rule keyed by a dispute reason code.
/// When the attested carrier status matches `required_carrier_status`
/// exactly, the rule's `auto_verdict` is applied instantly.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeRule {
    /// Dispute reason code that indexes this rule.
    pub reason_code: u32,
    /// Exact carrier tracking status required to trigger `auto_verdict`.
    pub required_carrier_status: Symbol,
    /// Verdict applied when the attestation matches.
    pub auto_verdict: DisputeVerdict,
}

/// Signed carrier tracking attestation submitted as evidence.
/// The attestation is signed by a registered carrier Ed25519 key and covers
/// the dispute identifier and the reported tracking status.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CarrierAttestation {
    /// Dispute identifier covered by the attestation.
    pub dispute_id: u64,
    /// Carrier-reported tracking status.
    pub carrier_status: Symbol,
    /// Registered carrier account identifier.
    pub signer: Address,
    /// Ed25519 signature over the canonical message bytes.
    pub signature: BytesN<64>,
}

/// Result of evaluating a dispute against the precedent registry.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolutionOutcome {
    /// A rule matched and the dispute was resolved automatically.
    Resolved(DisputeVerdict),
    /// No rule matched, or the evidence was insufficient; escalate to a
    /// human arbiter.
    Escalated,
}

/// Errors raised by the precedent registry.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum PrecedentError {
    /// Contract has already been initialized.
    AlreadyInitialized = 1,
    /// Contract has not been initialized yet.
    NotInitialized = 2,
    /// Caller or carrier signer is not authorized.
    Unauthorized = 3,
    /// No rule exists for the specified reason code.
    RuleNotFound = 4,
    /// Attestation payload is malformed.
    InvalidAttestation = 5,
    /// Attestation signature verification failed.
    InvalidSignature = 6,
    /// Attestation does not match the target dispute.
    DisputeMismatch = 7,
}

/// Persistent storage keys for [`PrecedentRegistry`].
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DataKey {
    /// Admin address authorized to manage rules and carriers.
    Admin,
    /// Map of `reason_code -> DisputeRule`.
    Rules,
    /// Registered carrier account mapped to its Ed25519 public key.
    Carrier(Address),
}

const DOMAIN_SEP: &[u8] = b"delego-carrier-attestation-v1";

/// Precedent registry contract.
///
/// Storage:
/// - `DataKey::Admin`: `Address` authorized to upsert rules and carriers.
/// - `DataKey::Carrier(Address)`: `BytesN<32>` Ed25519 public key for a registered carrier signer.
/// - `DataKey::Rules`: `Map<u32, DisputeRule>` indexed by reason code.
#[contract]
pub struct PrecedentRegistry;

#[contractimpl]
impl PrecedentRegistry {
    /// One-time initialization with the admin authority.
    pub fn initialize(env: Env, admin: Address) {
        let key = DataKey::Admin;
        if env.storage().persistent().has(&key) {
            panic_with_error!(&env, PrecedentError::AlreadyInitialized);
        }
        env.storage().persistent().set(&key, &admin);
        bump(&env, &key);
    }

    /// Register or replace a precedent rule. Admin only.
    pub fn upsert_rule(env: Env, rule: DisputeRule) {
        let admin = read_admin(&env);
        admin.require_auth();

        let rules_key = DataKey::Rules;
        let mut rules = read_rules(&env);
        rules.set(rule.reason_code, rule.clone());
        env.storage().persistent().set(&rules_key, &rules);
        bump(&env, &rules_key);

        env.events().publish(
            (symbol_short!("prec"), symbol_short!("rule_set")),
            rule,
        );
    }

    /// Remove a precedent rule. Admin only.
    pub fn remove_rule(env: Env, reason_code: u32) {
        let admin = read_admin(&env);
        admin.require_auth();

        let rules_key = DataKey::Rules;
        let mut rules = read_rules(&env);
        if !rules.contains_key(reason_code) {
            panic_with_error!(&env, PrecedentError::RuleNotFound);
        }
        rules.remove(reason_code);
        env.storage().persistent().set(&rules_key, &rules);
        bump(&env, &rules_key);

        env.events().publish(
            (symbol_short!("prec"), symbol_short!("rule_del")),
            reason_code,
        );
    }

    /// Register a carrier account and its Ed25519 public key. Admin only.
    pub fn register_carrier(env: Env, carrier: Address, pubkey: BytesN<32>) {
        let admin = read_admin(&env);
        admin.require_auth();

        let key = DataKey::Carrier(carrier.clone());
        env.storage().persistent().set(&key, &pubkey);
        bump(&env, &key);

        env.events().publish(
            (symbol_short!("prec"), symbol_short!("car_add")),
            (carrier, pubkey),
        );
    }

    /// Deregister a carrier account so its attestations are no longer accepted.
    /// Admin only.
    pub fn deregister_carrier(env: Env, carrier: Address) {
        let admin = read_admin(&env);
        admin.require_auth();

        let key = DataKey::Carrier(carrier.clone());
        if !env.storage().persistent().has(&key) {
            panic_with_error!(&env, PrecedentError::Unauthorized);
        }
        env.storage().persistent().remove(&key);

        env.events().publish(
            (symbol_short!("prec"), symbol_short!("car_del")),
            carrier,
        );
    }

    /// Return the registered Ed25519 public key for a carrier, if any.
    pub fn get_carrier_pubkey(env: Env, carrier: Address) -> Option<BytesN<32>> {
        let key = DataKey::Carrier(carrier);
        let pubkey: Option<BytesN<32>> = env.storage().persistent().get(&key);
        if pubkey.is_some() {
            bump(&env, &key);
        }
        pubkey
    }

    /// Return the rule for a reason code, if any.
    pub fn get_rule(env: Env, reason_code: u32) -> Option<DisputeRule> {
        read_rules(&env).get(reason_code)
    }

    /// Evaluate a signed carrier attestation against the precedent rule
    /// for the given reason code.
    ///
    /// - Verifies that the signer is a registered carrier and verifies the
    ///   Ed25519 signature over the canonical attestation message.
    /// - Matches the attested carrier status against the rule's
    ///   `required_carrier_status` exactly.
    /// - Returns `Resolved(verdict)` on a clear-cut match, otherwise
    ///   `Escalated` so the caller falls back to human arbitration.
    pub fn evaluate_dispute(
        env: Env,
        reason_code: u32,
        attestation: CarrierAttestation,
    ) -> ResolutionOutcome {
        // Only registered carriers may attest.
        let carrier_key = DataKey::Carrier(attestation.signer.clone());
        let carrier_pubkey: BytesN<32> = env
            .storage()
            .persistent()
            .get(&carrier_key)
            .unwrap_or_else(|| panic_with_error!(&env, PrecedentError::Unauthorized));
        bump(&env, &carrier_key);

        // Verify the carrier Ed25519 signature over the canonical message.
        // Traps if the signature is invalid.
        let message = attestation_message(&env, &attestation);
        env.crypto()
            .ed25519_verify(&carrier_pubkey, &message, &attestation.signature);

        // Look up the rule for this reason code.
        let rules = read_rules(&env);
        let outcome = match rules.get(reason_code) {
            Some(rule) if attestation.carrier_status == rule.required_carrier_status => {
                ResolutionOutcome::Resolved(rule.auto_verdict)
            }
            _ => ResolutionOutcome::Escalated,
        };

        env.events().publish(
            (symbol_short!("prec"), symbol_short!("eval")),
            (attestation.dispute_id, reason_code, outcome.clone()),
        );
        outcome
    }
}

fn bump(env: &Env, key: &DataKey) {
    if env.storage().persistent().has(key) {
        env.storage().persistent().extend_ttl(
            key,
            PERSISTENT_BUMP_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
    }
}

fn read_admin(env: &Env) -> Address {
    let key = DataKey::Admin;
    let admin: Address = env
        .storage()
        .persistent()
        .get(&key)
        .unwrap_or_else(|| panic_with_error!(env, PrecedentError::NotInitialized));
    bump(env, &key);
    admin
}

fn read_rules(env: &Env) -> Map<u32, DisputeRule> {
    let key = DataKey::Rules;
    let rules: Option<Map<u32, DisputeRule>> = env.storage().persistent().get(&key);
    if rules.is_some() {
        bump(env, &key);
    }
    rules.unwrap_or_else(|| Map::new(env))
}

/// Canonical message bytes signed by the carrier.
/// Format: domain separator || dispute_id (BE) || carrier_status (XDR).
pub(crate) fn attestation_message(env: &Env, attestation: &CarrierAttestation) -> Bytes {
    let mut m = Bytes::from_slice(env, DOMAIN_SEP);
    m.extend_from_slice(&attestation.dispute_id.to_be_bytes());
    m.append(&attestation.carrier_status.clone().to_xdr(env));
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use soroban_sdk::testutils::Address as _;
    use std::vec::Vec as StdVec;

    fn setup<'a>(env: &'a Env) -> (PrecedentRegistryClient<'a>, Address) {
        env.mock_all_auths();
        let admin = Address::generate(env);
        let contract_id = env.register(PrecedentRegistry, ());
        let client = PrecedentRegistryClient::new(env, &contract_id);
        client.initialize(&admin);
        (client, admin)
    }

    fn sign_attestation(
        env: &Env,
        signing_key: &SigningKey,
        dispute_id: u64,
        carrier_status: Symbol,
        signer: Address,
    ) -> CarrierAttestation {
        let mut att = CarrierAttestation {
            dispute_id,
            carrier_status,
            signer,
            signature: BytesN::from_array(env, &[0u8; 64]),
        };
        let msg = attestation_message(env, &att);
        let mut buf: StdVec<u8> = std::vec![0u8; msg.len() as usize];
        msg.copy_into_slice(&mut buf);
        let sig = signing_key.sign(&buf);
        att.signature = BytesN::from_array(env, &sig.to_bytes());
        att
    }

    #[test]
    fn rule_matching_resolves_and_escalates() {
        let env = Env::default();
        let (client, _admin) = setup(&env);

        let carrier = Address::generate(&env);
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let pubkey = BytesN::from_array(&env, &signing_key.verifying_key().to_bytes());
        client.register_carrier(&carrier, &pubkey);

        let rule = DisputeRule {
            reason_code: 101,
            required_carrier_status: symbol_short!("lost"),
            auto_verdict: DisputeVerdict::RefundBuyer,
        };
        client.upsert_rule(&rule);
        assert_eq!(client.get_rule(&101), Some(rule.clone()));

        // Matching status -> Resolved
        let att_match = sign_attestation(&env, &signing_key, 1, symbol_short!("lost"), carrier.clone());
        assert_eq!(
            client.evaluate_dispute(&101, &att_match),
            ResolutionOutcome::Resolved(DisputeVerdict::RefundBuyer)
        );

        // Mismatched status -> Escalated
        let att_mismatch =
            sign_attestation(&env, &signing_key, 2, symbol_short!("deliv"), carrier.clone());
        assert_eq!(
            client.evaluate_dispute(&101, &att_mismatch),
            ResolutionOutcome::Escalated
        );

        // Unmapped reason code -> Escalated
        assert_eq!(
            client.evaluate_dispute(&999, &att_match),
            ResolutionOutcome::Escalated
        );

        // Remove rule -> Escalated
        client.remove_rule(&101);
        assert_eq!(client.get_rule(&101), None);
        assert_eq!(
            client.evaluate_dispute(&101, &att_match),
            ResolutionOutcome::Escalated
        );
    }

    #[test]
    fn carrier_registration_and_deregistration() {
        let env = Env::default();
        let (client, _admin) = setup(&env);

        let carrier = Address::generate(&env);
        let signing_key = SigningKey::from_bytes(&[3u8; 32]);
        let pubkey = BytesN::from_array(&env, &signing_key.verifying_key().to_bytes());

        assert_eq!(client.get_carrier_pubkey(&carrier), None);
        client.register_carrier(&carrier, &pubkey);
        assert_eq!(client.get_carrier_pubkey(&carrier), Some(pubkey));

        client.deregister_carrier(&carrier);
        assert_eq!(client.get_carrier_pubkey(&carrier), None);

        let att = sign_attestation(&env, &signing_key, 1, symbol_short!("lost"), carrier);
        assert_eq!(
            client.try_evaluate_dispute(&1, &att),
            Err(Ok(soroban_sdk::Error::from_contract_error(
                PrecedentError::Unauthorized as u32
            )))
        );
    }

    #[test]
    #[should_panic]
    fn evaluate_dispute_rejects_invalid_signature() {
        let env = Env::default();
        let (client, _admin) = setup(&env);

        let carrier = Address::generate(&env);
        let signing_key = SigningKey::from_bytes(&[5u8; 32]);
        let wrong_key = SigningKey::from_bytes(&[9u8; 32]);
        let pubkey = BytesN::from_array(&env, &signing_key.verifying_key().to_bytes());
        client.register_carrier(&carrier, &pubkey);

        let att = sign_attestation(&env, &wrong_key, 42, symbol_short!("lost"), carrier);
        client.evaluate_dispute(&1, &att);
    }
}
