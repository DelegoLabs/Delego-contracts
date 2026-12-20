use super::*;
use soroban_sdk::xdr::ToXdr;
use soroban_sdk::Bytes;
use soroban_sdk::BytesN;

/// Minimum wall-clock review period for critical administrative changes.
pub const ADMIN_ACTION_DELAY_SECONDS: u64 = 86_400;
/// Approximate day of ledgers; the timestamp gate also enforces a real day.
pub const ADMIN_ACTION_DELAY_LEDGERS: u32 = 17_280;

/// Supported changes. The enum discriminant and every argument are committed.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AdminAction {
    /// Change the fee rate without changing its recipient.
    Fee(u32),
    /// Change the fee rate and recipient together.
    FeeConfig(u32, Address),
    /// Replace the multi-treasury fee distribution (empty clears it).
    FeeDistribution(Vec<TreasuryShare>),
    /// Add a token contract to the whitelist.
    AddToken(Address),
    /// Remove a token contract from the whitelist.
    RemoveToken(Address),
    /// Rotate the guardian after the existing guardian's veto period.
    Guardian(Address),
    /// Authorize a courier public key to sign delivery vouchers.
    AddCourier(BytesN<32>),
    /// Revoke a courier public key.
    RemoveCourier(BytesN<32>),
    /// Replace the tiered fee table used for volume-based discounts.
    FeeTiers(Vec<FeeTierConfig>),
}

/// Public commitment and review state for a queued administrative change.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingAdminAction {
    /// Operation name for indexers.
    pub action_type: Symbol,
    /// SHA-256 of the complete typed action's XDR encoding.
    pub payload: BytesN<32>,
    /// Earliest ledger at which execution is permitted.
    pub unlock_ledger: u32,
    /// A veto permanently prevents execution of this proposal ID.
    pub is_vetoed: bool,
}

/// Full proposal, including the timestamp gate and committed arguments.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuedAdminAction {
    /// Review state and payload commitment.
    pub pending: PendingAdminAction,
    /// Arguments used at execution, never supplied by the executor.
    pub action: AdminAction,
    /// Earliest timestamp at which execution is permitted.
    pub unlock_timestamp: u64,
}

#[contracttype]
#[derive(Clone)]
pub(crate) enum AdminActionKey {
    Guardian,
    LastId,
    Proposal(u64),
    Current(BytesN<32>),
    Courier(BytesN<32>),
    CourierCount,
}

fn commitment(env: &Env, action: &AdminAction) -> BytesN<32> {
    env.crypto().sha256(&action.clone().to_xdr(env)).into()
}

fn action_type(action: &AdminAction) -> Symbol {
    match action {
        AdminAction::Fee(_) => symbol_short!("fee"),
        AdminAction::FeeConfig(_, _) => symbol_short!("fee_cfg"),
        AdminAction::FeeDistribution(_) => symbol_short!("fee_dist"),
        AdminAction::AddToken(_) => symbol_short!("token_add"),
        AdminAction::RemoveToken(_) => symbol_short!("token_del"),
        AdminAction::Guardian(_) => symbol_short!("guardian"),
        AdminAction::AddCourier(_) => symbol_short!("cour_add"),
        AdminAction::RemoveCourier(_) => symbol_short!("cour_del"),
        AdminAction::FeeTiers(_) => symbol_short!("fee_tier"),
    }
}

fn validate(env: &Env, action: &AdminAction) -> Result<(), EscrowError> {
    match action {
        AdminAction::Fee(bps) | AdminAction::FeeConfig(bps, _) if *bps > 1000 => {
            return Err(EscrowError::InvalidFeeBps);
        }
        AdminAction::FeeDistribution(shares) => {
            if shares.len() > MAX_TREASURIES {
                return Err(EscrowError::MaxTreasuriesExceeded);
            }
            let mut total = 0u32;
            for share in shares.iter() {
                if is_zero_address(env, &share.treasury) {
                    return Err(EscrowError::InvalidAddress);
                }
                if share.bps == 0 {
                    return Err(EscrowError::InvalidFeeBps);
                }
                total = total
                    .checked_add(share.bps)
                    .ok_or(EscrowError::InvalidFeeBps)?;
            }
            if total > 1000 {
                return Err(EscrowError::InvalidFeeBps);
            }
        }
        AdminAction::FeeTiers(tiers) => {
            if tiers.len() == 0 {
                return Err(EscrowError::InvalidFeeBps);
            }
            if tiers.len() > MAX_FEE_TIERS {
                return Err(EscrowError::TierLimitExceeded);
            }
            let mut last_threshold: i128 = -1;
            for tier in tiers.iter() {
                if tier.volume_threshold_stroops < 0 {
                    return Err(EscrowError::InvalidFeeBps);
                }
                if tier.fee_basis_points > 1000 {
                    return Err(EscrowError::InvalidFeeBps);
                }
                if tier.volume_threshold_stroops <= last_threshold {
                    return Err(EscrowError::InvalidFeeBps);
                }
                last_threshold = tier.volume_threshold_stroops;
            }
        }
        _ => {}
    }
    match action {
        AdminAction::FeeConfig(_, address)
        | AdminAction::AddToken(address)
        | AdminAction::RemoveToken(address)
        | AdminAction::Guardian(address)
            if is_zero_address(env, address) =>
        {
            Err(EscrowError::InvalidAddress)
        }
        AdminAction::AddCourier(key) | AdminAction::RemoveCourier(key) => {
            let _ = key;
            Ok(())
        }
        AdminAction::FeeTiers(_) => Ok(()),
        _ => Ok(()),
    }
}

fn store(env: &Env, id: u64, proposal: &QueuedAdminAction) {
    let key = AdminActionKey::Proposal(id);
    env.storage().persistent().set(&key, proposal);
    env.storage()
        .persistent()
        .extend_ttl(&key, PERSISTENT_BUMP_THRESHOLD, PERSISTENT_BUMP_AMOUNT);
}

/// Consume the approval only inside the transaction applying the exact action.
/// A later error rolls this removal back with the rest of the invocation.
pub(super) fn consume(env: &Env, action: AdminAction) -> Result<(), EscrowError> {
    let digest = commitment(env, &action);
    let index = AdminActionKey::Current(digest);
    let id: u64 = env
        .storage()
        .persistent()
        .get(&index)
        .ok_or(EscrowError::AdminActionNotFound)?;
    let proposal = EscrowContract::get_admin_action(env.clone(), id)
        .ok_or(EscrowError::AdminActionNotFound)?;
    if proposal.pending.is_vetoed {
        return Err(EscrowError::AdminActionVetoed);
    }
    if env.ledger().sequence() < proposal.pending.unlock_ledger
        || env.ledger().timestamp() < proposal.unlock_timestamp
    {
        return Err(EscrowError::AdminActionLocked);
    }
    env.storage().persistent().remove(&index);
    env.storage()
        .persistent()
        .remove(&AdminActionKey::Proposal(id));
    env.events()
        .publish((symbol_short!("admin"), symbol_short!("executed")), id);
    Ok(())
}

#[contractimpl]
impl EscrowContract {
    /// Bootstrap once, with primary-admin and guardian consent. Thereafter use
    /// a queued `Guardian` action; the old guardian retains the right to veto.
    pub fn set_security_guardian(
        env: Env,
        admin: Address,
        guardian: Address,
    ) -> Result<(), EscrowError> {
        admin.require_auth();
        Self::require_role(&env, &admin, ContractRole::Admin)?;
        if env.storage().instance().has(&AdminActionKey::Guardian) {
            return Err(EscrowError::GuardianAlreadySet);
        }
        validate(&env, &AdminAction::Guardian(guardian.clone()))?;
        guardian.require_auth();
        env.storage()
            .instance()
            .set(&AdminActionKey::Guardian, &guardian);
        env.events().publish(
            (symbol_short!("admin"), symbol_short!("guardian")),
            guardian,
        );
        Ok(())
    }

    /// Current security council address (may itself be a multisig contract).
    pub fn get_security_guardian(env: Env) -> Option<Address> {
        env.storage().instance().get(&AdminActionKey::Guardian)
    }

    /// Queue validated arguments for review. Duplicate live proposals are
    /// rejected. Re-proposing a vetoed action creates a fresh ID and full delay.
    pub fn queue_admin_action(
        env: Env,
        admin: Address,
        action: AdminAction,
    ) -> Result<u64, EscrowError> {
        admin.require_auth();
        let authorized = match &action {
            AdminAction::Fee(_)
            | AdminAction::FeeConfig(_, _)
            | AdminAction::FeeDistribution(_) => {
                Self::has_role(env.clone(), admin.clone(), ContractRole::FeeManager)
            }
            AdminAction::FeeTiers(_) => {
                Self::has_role(env.clone(), admin.clone(), ContractRole::FeeManager)
            }
            _ => Self::is_admin(env.clone(), admin.clone()),
        };
        if !authorized {
            return Err(EscrowError::Unauthorized);
        }
        if Self::get_security_guardian(env.clone()).is_none() {
            return Err(EscrowError::GuardianNotSet);
        }
        validate(&env, &action)?;
        let digest = commitment(&env, &action);
        let index = AdminActionKey::Current(digest.clone());
        if let Some(id) = env.storage().persistent().get::<_, u64>(&index) {
            if let Some(old) = Self::get_admin_action(env.clone(), id) {
                if !old.pending.is_vetoed {
                    return Err(EscrowError::AdminActionAlreadyQueued);
                }
            }
        }
        let id = env
            .storage()
            .instance()
            .get::<_, u64>(&AdminActionKey::LastId)
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(EscrowError::AdminActionOverflow)?;
        let proposal = QueuedAdminAction {
            pending: PendingAdminAction {
                action_type: action_type(&action),
                payload: digest,
                unlock_ledger: env
                    .ledger()
                    .sequence()
                    .checked_add(ADMIN_ACTION_DELAY_LEDGERS)
                    .ok_or(EscrowError::AdminActionOverflow)?,
                is_vetoed: false,
            },
            action,
            unlock_timestamp: env
                .ledger()
                .timestamp()
                .checked_add(ADMIN_ACTION_DELAY_SECONDS)
                .ok_or(EscrowError::AdminActionOverflow)?,
        };
        // Keep the contract and its guardian alive throughout the review window.
        env.storage()
            .instance()
            .extend_ttl(PERSISTENT_BUMP_THRESHOLD, PERSISTENT_BUMP_AMOUNT);
        store(&env, id, &proposal);
        env.storage().persistent().set(&index, &id);
        env.storage().persistent().extend_ttl(
            &index,
            PERSISTENT_BUMP_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
        env.storage().instance().set(&AdminActionKey::LastId, &id);
        env.events().publish(
            (symbol_short!("admin"), symbol_short!("queued")),
            (id, proposal),
        );
        Ok(id)
    }

    /// Inspect pending arguments and both execution thresholds. Executed or
    /// expired proposals return `None`; expiry never authorizes execution.
    pub fn get_admin_action(env: Env, id: u64) -> Option<QueuedAdminAction> {
        let key = AdminActionKey::Proposal(id);
        let proposal: Option<QueuedAdminAction> = env.storage().persistent().get(&key);
        if proposal.is_some() {
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_BUMP_THRESHOLD, PERSISTENT_BUMP_AMOUNT);
        }
        proposal
    }

    /// Veto a proposal, including after unlock until it has been executed.
    pub fn veto_admin_action(env: Env, guardian: Address, id: u64) -> Result<(), EscrowError> {
        guardian.require_auth();
        if Self::get_security_guardian(env.clone()) != Some(guardian) {
            return Err(EscrowError::Unauthorized);
        }
        let mut proposal =
            Self::get_admin_action(env.clone(), id).ok_or(EscrowError::AdminActionNotFound)?;
        proposal.pending.is_vetoed = true;
        store(&env, id, &proposal);
        env.events()
            .publish((symbol_short!("admin"), symbol_short!("vetoed")), id);
        Ok(())
    }

    /// Execute the stored proposal with current admin authorization. Legacy
    /// setters use the same consume gate and cannot bypass this review period.
    pub fn execute_admin_action(env: Env, admin: Address, id: u64) -> Result<bool, EscrowError> {
        admin.require_auth();
        let proposal =
            Self::get_admin_action(env.clone(), id).ok_or(EscrowError::AdminActionNotFound)?;
        let authorized = match &proposal.action {
            AdminAction::Fee(_)
            | AdminAction::FeeConfig(_, _)
            | AdminAction::FeeDistribution(_) => {
                Self::has_role(env.clone(), admin.clone(), ContractRole::FeeManager)
            }
            AdminAction::FeeTiers(_) => {
                Self::has_role(env.clone(), admin.clone(), ContractRole::FeeManager)
            }
            _ => Self::is_admin(env.clone(), admin.clone()),
        };
        if !authorized {
            return Err(EscrowError::Unauthorized);
        }
        if proposal.pending.is_vetoed {
            return Err(EscrowError::AdminActionVetoed);
        }
        match proposal.action.clone() {
            AdminAction::Fee(bps) => Self::update_fee(env, admin, bps),
            AdminAction::FeeDistribution(shares) => Self::set_fee_distribution(env, admin, shares),
            AdminAction::AddToken(token) => {
                consume(&env, proposal.action)?;
                EscrowContract::add_token_internal(&env, admin, token)
            }
            AdminAction::RemoveToken(token) => {
                consume(&env, proposal.action)?;
                EscrowContract::remove_token_internal(&env, admin, token)
            }
            AdminAction::FeeConfig(fee_bps, treasury) => {
                admin.require_auth();
                consume(&env, proposal.action)?;
                // Preserve the existing floor/ceiling when only updating fee_bps + treasury.
                let existing: Option<FeeConfig> = env.storage().instance().get(&DataKey::FeeConfig);
                let (min_floor, max_ceil) = existing
                    .map(|c| (c.min_fee_floor_stroops, c.max_fee_ceiling_stroops))
                    .unwrap_or((DEFAULT_MIN_FEE_STROOPS, 0));
                env.storage().instance().set(
                    &DataKey::FeeConfig,
                    &FeeConfig {
                        fee_bps: fee_bps,
                        treasury,
                        min_fee_floor_stroops: min_floor,
                        max_fee_ceiling_stroops: max_ceil,
                    },
                );
                // Remove obsolete pre-upgrade scheduling state, never auto-apply it.
                env.storage()
                    .instance()
                    .remove(&DataKey::ScheduledFeeUpdate);
                Ok(true)
            }
            AdminAction::Guardian(guardian) => {
                admin.require_auth();
                guardian.require_auth();
                consume(&env, proposal.action)?;
                env.storage()
                    .instance()
                    .set(&AdminActionKey::Guardian, &guardian);
                env.events().publish(
                    (symbol_short!("admin"), symbol_short!("guardian")),
                    guardian,
                );
                Ok(true)
            }
            AdminAction::AddCourier(key) => {
                admin.require_auth();
                consume(&env, proposal.action)?;
                Self::add_courier(env, key);
                Ok(true)
            }
            AdminAction::RemoveCourier(key) => {
                admin.require_auth();
                consume(&env, proposal.action)?;
                Self::remove_courier(env, key);
                Ok(true)
            }
            AdminAction::FeeTiers(tiers) => {
                admin.require_auth();
                consume(&env, proposal.action)?;
                Self::apply_fee_tiers(env, tiers);
                Ok(true)
            }
        }
    }

    /// Register an authorized courier public key. Only reachable through the
    /// queued admin action gate, so it inherits the review period and veto.
    pub(super) fn add_courier(env: Env, key: BytesN<32>) {
        let storage_key = AdminActionKey::Courier(key.clone());
        if !env.storage().persistent().has(&storage_key) {
            env.storage().persistent().set(&storage_key, &true);
            env.storage().persistent().extend_ttl(
                &storage_key,
                PERSISTENT_BUMP_THRESHOLD,
                PERSISTENT_BUMP_AMOUNT,
            );
            let count: u32 = env
                .storage()
                .instance()
                .get(&AdminActionKey::CourierCount)
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&AdminActionKey::CourierCount, &(count + 1));
        }
        env.events()
            .publish((symbol_short!("courier"), symbol_short!("added")), key);
    }

    /// Revoke a courier public key so future vouchers from it are rejected.
    pub(super) fn remove_courier(env: Env, key: BytesN<32>) {
        let storage_key = AdminActionKey::Courier(key.clone());
        if env.storage().persistent().has(&storage_key) {
            env.storage().persistent().remove(&storage_key);
            let count: u32 = env
                .storage()
                .instance()
                .get(&AdminActionKey::CourierCount)
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&AdminActionKey::CourierCount, &count.saturating_sub(1));
        }
        env.events()
            .publish((symbol_short!("courier"), symbol_short!("removed")), key);
    }

    /// Whether a courier public key is currently authorized.
    pub fn is_authorized_courier(env: Env, key: BytesN<32>) -> bool {
        let storage_key = AdminActionKey::Courier(key);
        let authorized = env.storage().persistent().get::<_, bool>(&storage_key);
        if authorized.is_some() {
            env.storage().persistent().extend_ttl(
                &storage_key,
                PERSISTENT_BUMP_THRESHOLD,
                PERSISTENT_BUMP_AMOUNT,
            );
        }
        authorized.unwrap_or(false)
    }

    /// Persist the tiered fee table used for volume-based commission discounts.
    /// Tiers must be strictly ascending by threshold; the first tier is the
    /// baseline applied to merchants below any higher threshold.
    ///
    /// Issue #843: the governance table is written to the single canonical
    /// `DataKey::FeeTiers` (`Vec<FeeTier>`) that `compute_fee_amount` /
    /// `effective_fee_bps` read, so a timelocked update takes effect on the
    /// next release.
    pub(super) fn apply_fee_tiers(env: Env, tiers: Vec<FeeTierConfig>) {
        let mut canonical: Vec<FeeTier> = Vec::new(&env);
        for tier in tiers.iter() {
            canonical.push_back(FeeTier {
                min_volume: tier.volume_threshold_stroops,
                fee_bps: tier.fee_basis_points,
            });
        }
        env.storage().instance().set(&DataKey::FeeTiers, &canonical);
        env.events()
            .publish((symbol_short!("admin"), symbol_short!("fee_tier")), tiers);
    }

    /// Current tiered fee table, if configured, read from the canonical
    /// `DataKey::FeeTiers` store.
    pub fn current_fee_tiers(env: Env) -> Vec<FeeTierConfig> {
        let tiers: Vec<FeeTier> = env
            .storage()
            .instance()
            .get(&DataKey::FeeTiers)
            .unwrap_or(Vec::new(&env));
        let mut out: Vec<FeeTierConfig> = Vec::new(&env);
        for tier in tiers.iter() {
            out.push_back(FeeTierConfig {
                volume_threshold_stroops: tier.min_volume,
                fee_basis_points: tier.fee_bps,
            });
        }
        out
    }

    /// Resolve the applicable fee basis points for a merchant given their
    /// lifetime settled volume. Falls back to the flat `FeeConfig` rate when
    /// no tier table is configured. Uses checked arithmetic throughout and
    /// never divides, so zero-volume merchants are handled safely.
    pub fn resolve_fee_bps(env: Env, lifetime_settled_stroops: i128) -> u32 {
        let tiers = Self::current_fee_tiers(env.clone());
        if tiers.len() == 0 {
            return match Self::get_fee_config(env) {
                Ok(config) => config.fee_bps,
                Err(_) => 0,
            };
        }
        let mut selected: u32 = tiers.get(0).unwrap().fee_basis_points;
        for tier in tiers.iter() {
            if lifetime_settled_stroops >= tier.volume_threshold_stroops {
                selected = tier.fee_basis_points;
            } else {
                break;
            }
        }
        selected
    }

    /// Compute the commission for an amount using the merchant's resolved
    /// tier. Scaling is done with i128 checked math and a single division by
    /// 10_000 (basis-point denominator), avoiding any zero-division risk.
    pub fn compute_tiered_fee(
        env: Env,
        amount_stroops: i128,
        lifetime_settled_stroops: i128,
    ) -> Result<i128, EscrowError> {
        if amount_stroops < 0 {
            return Err(EscrowError::InvalidAmount);
        }
        let bps = Self::resolve_fee_bps(env, lifetime_settled_stroops);
        let scaled = amount_stroops
            .checked_mul(bps as i128)
            .ok_or(EscrowError::AdminActionOverflow)?;
        let fee = scaled / 10_000i128;
        Ok(fee)
    }
}
