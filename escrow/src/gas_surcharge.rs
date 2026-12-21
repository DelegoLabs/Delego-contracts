//! Dynamic liquidity priority surcharge for relayers (congestion-aware).
//!
//! During severe ledger congestion (base fees spiking ~10x), the escrow
//! contract collects an optional priority surcharge that is forwarded to the
//! transaction submitter (relayer). The surcharge is strictly capped at
//! `MAX_PRIORITY_SURCHARGE_STROOPS` and can only be claimed by the relayer if
//! the transaction confirms within the configured target ledger window.

use soroban_sdk::{contractimpl, contracttype, symbol_short, Address, Env};

use crate::{
    fee_calculation, token_transfer, EscrowContract, EscrowContractArgs, EscrowContractClient,
    EscrowError,
};

/// Hard cap on the priority surcharge, in stroops.
pub const MAX_PRIORITY_SURCHARGE_STROOPS: i128 = 10_000;

/// Congestion multiplier at or below which no surcharge applies.
pub const CONGESTION_THRESHOLD: u32 = 1;

/// Number of ledgers after the submission ledger within which a transaction
/// must confirm for the relayer to claim the surcharge.
pub const TARGET_LEDGER_WINDOW: u32 = 5;

/// Storage key layout for surcharge configuration and records.
#[contracttype]
#[derive(Clone)]
pub enum SurchargeKey {
    /// Surcharge recorded for a given escrow id.
    Pending(u64),
    /// Admin-managed [`SurchargeConfig`].
    Config,
}

/// Admin-managed surcharge configuration.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SurchargeConfig {
    /// Token the surcharge is paid out in (typically the native XLM SAC).
    pub token: Address,
    /// Network minimum base fee, in stroops, used to derive congestion.
    pub min_base_fee: u32,
}

/// A surcharge owed to the relayer that submitted a congested-period escrow
/// action.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrioritySurcharge {
    pub escrow_id: u64,
    pub amount_stroops: i128,
    pub relayer: Address,
    pub claimed: bool,
    pub submitted_ledger: u32,
}

/// Computes the priority surcharge for the given congestion multiplier and
/// base fee, clamped to `MAX_PRIORITY_SURCHARGE_STROOPS`.
pub fn compute_priority_surcharge(congestion_multiplier: u32, base_fee: i128) -> i128 {
    if congestion_multiplier > CONGESTION_THRESHOLD {
        base_fee
            .saturating_mul(congestion_multiplier as i128)
            .clamp(0, MAX_PRIORITY_SURCHARGE_STROOPS)
    } else {
        0
    }
}

pub fn config(env: &Env) -> Option<SurchargeConfig> {
    env.storage().instance().get(&SurchargeKey::Config)
}

pub fn surcharge(env: &Env, escrow_id: u64) -> Option<PrioritySurcharge> {
    env.storage()
        .persistent()
        .get(&SurchargeKey::Pending(escrow_id))
}

/// Records a surcharge for `relayer` tied to `escrow_id`, submitted at the
/// current ledger. Returns the recorded amount (0 if no surcharge applies).
pub fn record_surcharge(
    env: &Env,
    escrow_id: u64,
    relayer: &Address,
    congestion_multiplier: u32,
    base_fee: i128,
) -> i128 {
    let amount = compute_priority_surcharge(congestion_multiplier, base_fee);
    if amount > 0 {
        let record = PrioritySurcharge {
            escrow_id,
            amount_stroops: amount,
            relayer: relayer.clone(),
            claimed: false,
            submitted_ledger: env.ledger().sequence(),
        };
        env.storage()
            .persistent()
            .set(&SurchargeKey::Pending(escrow_id), &record);
    }
    amount
}

/// Returns the amount `relayer` may claim for `escrow_id`.
///
/// # Errors
/// - [`EscrowError::SurchargeNotFound`] — nothing recorded for `escrow_id`.
/// - [`EscrowError::SurchargeAlreadyClaimed`] — already paid out.
/// - [`EscrowError::SurchargeUnauthorizedClaimer`] — `relayer` is not the recorded relayer.
/// - [`EscrowError::SurchargeClaimWindowExpired`] — past the target ledger window.
pub fn claimable_amount(
    env: &Env,
    escrow_id: u64,
    relayer: &Address,
) -> Result<i128, EscrowError> {
    let record = surcharge(env, escrow_id).ok_or(EscrowError::SurchargeNotFound)?;
    if record.claimed {
        return Err(EscrowError::SurchargeAlreadyClaimed);
    }
    if &record.relayer != relayer {
        return Err(EscrowError::SurchargeUnauthorizedClaimer);
    }
    let deadline = record
        .submitted_ledger
        .saturating_add(TARGET_LEDGER_WINDOW);
    if env.ledger().sequence() > deadline {
        return Err(EscrowError::SurchargeClaimWindowExpired);
    }
    Ok(record.amount_stroops.min(MAX_PRIORITY_SURCHARGE_STROOPS))
}

/// Claims the surcharge for `escrow_id`, marking it claimed so it cannot be
/// paid twice, and transfers it to `relayer` in the configured token.
pub fn claim_surcharge(
    env: &Env,
    escrow_id: u64,
    relayer: &Address,
) -> Result<i128, EscrowError> {
    relayer.require_auth();
    let cfg = config(env).ok_or(EscrowError::FeeConfigNotSet)?;
    let amount = claimable_amount(env, escrow_id, relayer)?;
    let mut record = surcharge(env, escrow_id).ok_or(EscrowError::SurchargeNotFound)?;
    record.claimed = true;
    env.storage()
        .persistent()
        .set(&SurchargeKey::Pending(escrow_id), &record);
    token_transfer::safe_token_transfer(env, &cfg.token, relayer, amount)?;
    Ok(amount)
}

#[contractimpl]
impl EscrowContract {
    /// Configure the surcharge payout token and network minimum base fee.
    pub fn set_surcharge_config(
        env: Env,
        admin: Address,
        token: Address,
        min_base_fee: u32,
    ) -> Result<(), EscrowError> {
        Self::require_admin(&env, &admin)?;
        if min_base_fee == 0 {
            return Err(EscrowError::InvalidAmount);
        }
        env.storage()
            .instance()
            .set(&SurchargeKey::Config, &SurchargeConfig { token, min_base_fee });
        Ok(())
    }

    pub fn get_surcharge_config(env: Env) -> Option<SurchargeConfig> {
        config(&env)
    }

    /// Record the priority surcharge owed to `relayer` for submitting an
    /// action on `escrow_id` while the observed base fee was
    /// `observed_base_fee`. Returns the recorded amount (0 when uncongested).
    pub fn record_priority_surcharge(
        env: Env,
        admin: Address,
        escrow_id: u64,
        relayer: Address,
        observed_base_fee: u32,
    ) -> Result<i128, EscrowError> {
        Self::require_admin(&env, &admin)?;
        let cfg = config(&env).ok_or(EscrowError::FeeConfigNotSet)?;
        if let Some(existing) = surcharge(&env, escrow_id) {
            if existing.claimed {
                return Err(EscrowError::SurchargeAlreadyClaimed);
            }
        }
        let multiplier = fee_calculation::congestion_multiplier(observed_base_fee, cfg.min_base_fee);
        let amount = record_surcharge(&env, escrow_id, &relayer, multiplier, cfg.min_base_fee as i128);
        if amount > 0 {
            env.events().publish(
                (symbol_short!("escrow"), symbol_short!("surch_rec")),
                (escrow_id, relayer, amount),
            );
        }
        Ok(amount)
    }

    pub fn get_priority_surcharge(env: Env, escrow_id: u64) -> Option<PrioritySurcharge> {
        surcharge(&env, escrow_id)
    }

    /// Pay out the recorded priority surcharge for `escrow_id` to `relayer`.
    pub fn claim_priority_surcharge(
        env: Env,
        relayer: Address,
        escrow_id: u64,
    ) -> Result<i128, EscrowError> {
        let amount = claim_surcharge(&env, escrow_id, &relayer)?;
        env.events().publish(
            (symbol_short!("escrow"), symbol_short!("surch_pay")),
            (escrow_id, relayer, amount),
        );
        Ok(amount)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_surcharge_below_threshold() {
        assert_eq!(compute_priority_surcharge(0, 100), 0);
        assert_eq!(compute_priority_surcharge(1, 100), 0);
    }

    #[test]
    fn surcharge_scales_with_congestion() {
        assert_eq!(compute_priority_surcharge(10, 100), 1_000);
    }

    #[test]
    fn surcharge_is_capped() {
        assert_eq!(
            compute_priority_surcharge(10, 1_000_000),
            MAX_PRIORITY_SURCHARGE_STROOPS
        );
    }

    #[test]
    fn surcharge_saturates_on_overflow() {
        assert_eq!(
            compute_priority_surcharge(u32::MAX, i128::MAX),
            MAX_PRIORITY_SURCHARGE_STROOPS
        );
    }

    mod contract {
        use super::super::*;
        use crate::{EscrowConfig, EscrowContractClient};
        use soroban_sdk::testutils::{Address as _, Ledger};
        use soroban_sdk::token::{self, StellarAssetClient};

        struct F<'a> {
            env: Env,
            client: EscrowContractClient<'a>,
            admin: Address,
            relayer: Address,
            token: Address,
        }

        fn setup<'a>() -> F<'a> {
            let env = Env::default();
            env.mock_all_auths();
            let admin = Address::generate(&env);
            let contract = env.register(
                EscrowContract,
                (EscrowConfig {
                    admin: admin.clone(),
                    fee_bps: 0,
                    treasury: Address::generate(&env),
                    min_amount: 1,
                    max_amount: 1_000_000_000,
                    min_fee_floor_stroops: 0,
                    max_fee_ceiling_stroops: 0,
                },),
            );
            let client = EscrowContractClient::new(&env, &contract);
            let token = env
                .register_stellar_asset_contract_v2(Address::generate(&env))
                .address();
            StellarAssetClient::new(&env, &token).mint(&contract, &1_000_000);
            client.set_surcharge_config(&admin, &token, &100);
            let relayer = Address::generate(&env);
            F { env, client, admin, relayer, token }
        }

        #[test]
        fn relayer_claims_surcharge_with_token_payout() {
            let f = setup();
            // 10x congestion: 100 * 10 = 1_000 stroops.
            let amount = f.client.record_priority_surcharge(&f.admin, &7, &f.relayer, &1_000);
            assert_eq!(amount, 1_000);
            assert_eq!(f.client.claim_priority_surcharge(&f.relayer, &7), 1_000);
            assert_eq!(token::Client::new(&f.env, &f.token).balance(&f.relayer), 1_000);
            assert!(f.client.get_priority_surcharge(&7).unwrap().claimed);
            assert_eq!(
                f.client.try_claim_priority_surcharge(&f.relayer, &7),
                Err(Ok(EscrowError::SurchargeAlreadyClaimed))
            );
        }

        #[test]
        fn typed_claim_errors() {
            let f = setup();
            assert_eq!(
                f.client.try_claim_priority_surcharge(&f.relayer, &1),
                Err(Ok(EscrowError::SurchargeNotFound))
            );
            f.client.record_priority_surcharge(&f.admin, &1, &f.relayer, &1_000);
            let other = Address::generate(&f.env);
            assert_eq!(
                f.client.try_claim_priority_surcharge(&other, &1),
                Err(Ok(EscrowError::SurchargeUnauthorizedClaimer))
            );
            let seq = f.env.ledger().sequence();
            f.env.ledger().set_sequence_number(seq + TARGET_LEDGER_WINDOW + 1);
            assert_eq!(
                f.client.try_claim_priority_surcharge(&f.relayer, &1),
                Err(Ok(EscrowError::SurchargeClaimWindowExpired))
            );
        }

        #[test]
        fn no_surcharge_recorded_without_congestion() {
            let f = setup();
            assert_eq!(f.client.record_priority_surcharge(&f.admin, &2, &f.relayer, &100), 0);
            assert_eq!(f.client.get_priority_surcharge(&2), None);
        }
    }
}
