use super::*;
use crate::token_transfer::safe_token_transfer;

/// One year of dormancy, in seconds, before the emergency escape hatch opens.
pub const EMERGENCY_RECOVERY_DORMANCY_SECS: u64 = 31_536_000;

/// Emergency recovery entry point for escrows whose parties are permanently
/// unavailable (frozen account or lost key).
pub trait EmergencyRecoveryTrait {
    fn timelocked_emergency_recover(
        env: Env,
        order_id: u64,
        recovery_address: Address,
    ) -> Result<bool, EscrowError>;
}

/// Emitted when an inactive escrow is recovered through the emergency hatch.
#[contracttype]
#[derive(Clone, Debug)]
pub struct EmergencyFundRecovered {
    pub order_id: u64,
    pub recovery_address: Address,
    pub amount_recovered: i128,
    pub recovered_at: u64,
}

fn recover_funds(env: &Env, order_id: u64, recovery_address: Address) -> Result<bool, EscrowError> {
    if is_zero_address(env, &recovery_address) {
        return Err(EscrowError::InvalidAddress);
    }

    let escrow_key = DataKey::Escrow(order_id);
    let mut record: EscrowRecord = env
        .storage()
        .persistent()
        .get(&escrow_key)
        .ok_or(EscrowError::NotFound)?;

    // Dormancy is measured from the last activity on the escrow, not from its
    // creation: a recently updated escrow is still live and must not be
    // swept through the escape hatch.
    let now = env.ledger().timestamp();
    let unlock_at = record
        .updated_at
        .checked_add(EMERGENCY_RECOVERY_DORMANCY_SECS)
        .ok_or(EscrowError::MathOverflow)?;
    if now <= unlock_at {
        return Err(EscrowError::EmergencyRescueTimelockNotElapsed);
    }

    match record.status {
        EscrowStatus::Funded | EscrowStatus::Disputed | EscrowStatus::Inspection => {}
        _ => return Err(EscrowError::EscrowNotEligibleForRescue),
    }

    let amount = record
        .amount
        .checked_sub(record.released_amount)
        .and_then(|rest| rest.checked_sub(record.refunded_amount))
        .ok_or(EscrowError::MathOverflow)?;
    if amount <= 0 {
        return Err(EscrowError::InsufficientEscrowBalance);
    }

    let proposal_key = DataKey::EmergencyRescueProposal(order_id);
    let mut proposal: Option<EmergencyRescueProposal> =
        env.storage().persistent().get(&proposal_key);
    if proposal.is_some() {
        env.storage().persistent().extend_ttl(
            &proposal_key,
            PERSISTENT_BUMP_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
    }

    if let Some(ref existing) = proposal {
        if existing.executed {
            return Err(EscrowError::EmergencyRescueAlreadyExecuted);
        }
        if existing.recovery_destination != recovery_address {
            return Err(EscrowError::InvalidAddress);
        }
        if EscrowContract::valid_upgrade_approvals(env, &existing.approvals)
            < EscrowContract::upgrade_threshold(env)
        {
            return Err(EscrowError::EmergencyRescueThresholdNotMet);
        }
    } else {
        // No stored approvals: require every current admin to authorize this
        // call. The signer set must still meet the configured M-of-N
        // threshold, so a single key can never recover funds alone.
        let primary: Option<Address> = env.storage().instance().get(&DataKey::Admin);
        let co_admins: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::AdminList)
            .unwrap_or_else(|| Vec::new(env));

        let mut signer_count = 0u32;
        if let Some(admin) = primary {
            admin.require_auth();
            signer_count += 1;
        }
        for admin in co_admins.iter() {
            admin.require_auth();
            signer_count += 1;
        }

        if signer_count < EscrowContract::upgrade_threshold(env) {
            return Err(EscrowError::EmergencyRescueThresholdNotMet);
        }
    }

    if let Some(ref mut existing) = proposal {
        existing.executed = true;
        env.storage().persistent().set(&proposal_key, existing);
        env.storage().persistent().extend_ttl(
            &proposal_key,
            PERSISTENT_BUMP_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
    }

    with_reentrancy_guard(env, || -> Result<(), EscrowError> {
        // Strict conservation: the whole remaining balance goes to the
        // recovery address as a refund slice, and cumulative disbursements
        // must never exceed the escrowed principal.
        assert_value_conservation(amount, amount, 0, 0)?;
        let new_refunded = record
            .refunded_amount
            .checked_add(amount)
            .ok_or(EscrowError::MathOverflow)?;
        // After recovery nothing remains held: released + refunded == amount.
        assert_value_conservation(record.amount, new_refunded, record.released_amount, 0)?;

        // --- Effects ---
        record.status = if record.released_amount > 0 {
            EscrowStatus::SettledWithPartialRefund
        } else {
            EscrowStatus::Refunded
        };
        record.refunded_amount = new_refunded;
        record.updated_at = now;
        env.storage().persistent().set(&escrow_key, &record);
        env.storage().persistent().extend_ttl(
            &escrow_key,
            PERSISTENT_BUMP_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
        env.storage()
            .persistent()
            .set(&DataKey::SettledLedger(order_id), &env.ledger().sequence());
        env.storage().persistent().extend_ttl(
            &DataKey::SettledLedger(order_id),
            PERSISTENT_BUMP_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
        let lst = lst_support::take_for_recovery(env, order_id);

        // --- Interactions ---
        blend_yield::redeem(env, record.escrow_id);
        safe_token_transfer(env, &record.token, &recovery_address, amount)?;
        if let Some((lst_token, shares)) = lst {
            if shares > 0 {
                safe_token_transfer(env, &lst_token, &recovery_address, shares)?;
            }
        }
        Ok(())
    })?;

    env.events().publish(
        (
            symbol_short!("escrow"),
            symbol_short!("emg_recov"),
            order_id,
        ),
        EmergencyFundRecovered {
            order_id,
            recovery_address,
            amount_recovered: amount,
            recovered_at: now,
        },
    );

    Ok(true)
}

#[contractimpl]
impl EscrowContract {
    /// Recover escrowed funds after 365 days of dormancy.
    ///
    /// A pre-approved emergency rescue proposal must meet the configured
    /// multisig threshold. When no proposal exists, the full admin signer set
    /// must authorize the call and that set must itself meet the threshold.
    pub fn timelocked_emergency_recover(
        env: Env,
        order_id: u64,
        recovery_address: Address,
    ) -> Result<bool, EscrowError> {
        recover_funds(&env, order_id, recovery_address)
    }
}

impl EmergencyRecoveryTrait for EscrowContract {
    fn timelocked_emergency_recover(
        env: Env,
        order_id: u64,
        recovery_address: Address,
    ) -> Result<bool, EscrowError> {
        recover_funds(&env, order_id, recovery_address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Ledger},
        token::{Client as TokenClient, StellarAssetClient},
        BytesN,
    };

    const PRINCIPAL: i128 = 1_000;

    fn setup<'a>(
        env: &Env,
        released: i128,
        updated_at: u64,
    ) -> (EscrowContractClient<'a>, Address, Address) {
        env.mock_all_auths();
        let admin = Address::generate(env);
        let contract_id = env.register(
            EscrowContract,
            (EscrowConfig {
                admin: admin.clone(),
                fee_bps: 0,
                treasury: Address::generate(env),
                min_amount: 1,
                max_amount: 1_000_000,
                min_fee_floor_stroops: 0,
                max_fee_ceiling_stroops: 0,
            },),
        );
        let token = env
            .register_stellar_asset_contract_v2(Address::generate(env))
            .address();
        StellarAssetClient::new(env, &token).mint(&contract_id, &(PRINCIPAL - released));

        let record = EscrowRecord {
            escrow_id: 1,
            buyer: Address::generate(env),
            seller: Address::generate(env),
            token: token.clone(),
            order_id: BytesN::from_array(env, &[0u8; 32]),
            amount: PRINCIPAL,
            released_amount: released,
            refunded_amount: 0,
            status: EscrowStatus::Funded,
            flags: EscrowFlags(0),
            created_at: 0,
            created_ledger: 0,
            updated_at,
            timeout_ledger: 2000,
            receipt_token_id: None,
        };
        env.as_contract(&contract_id, || {
            env.storage().persistent().set(&DataKey::Escrow(1), &record);
            let mut co_admins = Vec::new(env);
            co_admins.push_back(Address::generate(env));
            env.storage().instance().set(&DataKey::AdminList, &co_admins);
        });
        (EscrowContractClient::new(env, &contract_id), contract_id, token)
    }

    fn stored(env: &Env, contract_id: &Address) -> EscrowRecord {
        env.as_contract(contract_id, || {
            env.storage().persistent().get(&DataKey::Escrow(1)).unwrap()
        })
    }

    #[test]
    fn recently_updated_escrow_cannot_be_recovered() {
        let env = Env::default();
        // Created long ago, but touched shortly before "now".
        let updated_at = EMERGENCY_RECOVERY_DORMANCY_SECS * 2;
        let (client, _, _) = setup(&env, 0, updated_at);
        env.ledger().with_mut(|li| li.timestamp = updated_at + 60);

        let res = client.try_timelocked_emergency_recover(&1, &Address::generate(&env));
        assert_eq!(res, Err(Ok(EscrowError::EmergencyRescueTimelockNotElapsed)));
    }

    #[test]
    fn dormant_escrow_is_fully_refunded() {
        let env = Env::default();
        let (client, contract_id, token) = setup(&env, 0, 10);
        env.ledger()
            .with_mut(|li| li.timestamp = 10 + EMERGENCY_RECOVERY_DORMANCY_SECS + 1);

        let to = Address::generate(&env);
        assert!(client.timelocked_emergency_recover(&1, &to));
        assert_eq!(TokenClient::new(&env, &token).balance(&to), PRINCIPAL);
        let record = stored(&env, &contract_id);
        assert_eq!(record.status, EscrowStatus::Refunded);
        assert_eq!(record.refunded_amount, PRINCIPAL);
    }

    #[test]
    fn partially_released_escrow_settles_with_partial_refund() {
        let env = Env::default();
        let released = 400;
        let (client, contract_id, token) = setup(&env, released, 10);
        env.ledger()
            .with_mut(|li| li.timestamp = 10 + EMERGENCY_RECOVERY_DORMANCY_SECS + 1);

        let to = Address::generate(&env);
        assert!(client.timelocked_emergency_recover(&1, &to));
        assert_eq!(
            TokenClient::new(&env, &token).balance(&to),
            PRINCIPAL - released
        );
        let record = stored(&env, &contract_id);
        assert_eq!(record.status, EscrowStatus::SettledWithPartialRefund);
        assert_eq!(record.released_amount + record.refunded_amount, PRINCIPAL);
    }
}
