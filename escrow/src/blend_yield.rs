//! Opt-in, per-escrow accounting over Blend's non-collateral supply positions.
//! Failed pool calls or principal shortfalls abort the enclosing transaction.
use crate::checkpoint::{self, CheckpointError};
use crate::blend::{self, BlendLendingPool, BlendLendingPoolTrait};
use crate::EscrowError;
use delego_interfaces::blend::underlying;
use soroban_sdk::{
    contracterror, contracttype, panic_with_error, symbol_short, token, Address, Env,
};

pub(crate) const PERSISTENT_BUMP_THRESHOLD: u32 = 17_280;
pub(crate) const PERSISTENT_BUMP_AMOUNT: u32 = 518_400;

/// Configuration is immutable after funding.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YieldBearingEscrowConfig {
    /// An explicitly approved Blend V2 pool.
    pub lending_pool_contract: Address,
    /// The receipt ledger address: must equal the pool address.
    /// Blend does not deploy a transferable bUSDC token contract.
    pub b_token_address: Address,
    /// Realized interest paid by the first redemption, in underlying units.
    pub accrued_yield_stroops: i128,
    /// Buyer or a treasury selected with both buyer and admin authorization.
    pub yield_recipient: Address,
}

/// Errors use their own namespace instead of expanding the legacy escrow enum.
#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum BlendYieldError {
    /// Invalid, duplicate, or already-used configuration.
    InvalidConfig = 700,
    /// Pool response cannot be decoded or violates accounting expectations.
    InvalidPool = 701,
    /// Conversion or balance arithmetic overflowed.
    MathOverflow = 702,
    /// Redeemed balance does not cover this escrow's principal.
    PrincipalShortfall = 703,
    /// Position has already been funded.
    AlreadyFunded = 704,
}

#[contracttype]
#[derive(Clone)]
pub(crate) enum Key {
    BlendConfig(u64),
    BlendPosition(u64),
    /// Pool isolated by an emergency detach (issue #597).
    DetachedPool(Address),
    /// Principal written off a detached pool and settled from reserves.
    /// Keyed by (pool, token) to track different tokens separately.
    StrandedPrincipal(Address, Address),
}

#[contracttype]
#[derive(Clone)]
struct Position {
    token: Address,
    index: u32,
    shares: i128,
    principal: i128,
}

fn fail(env: &Env, error: BlendYieldError) -> ! {
    panic_with_error!(env, error)
}

fn checkpoint_fail(env: &Env, error: CheckpointError) -> ! {
    panic_with_error!(env, error)
}

fn checked(env: &Env, amount: Option<i128>) -> i128 {
    amount.unwrap_or_else(|| fail(env, BlendYieldError::MathOverflow))
}

fn bump(env: &Env, key: &Key) {
    env.storage()
        .persistent()
        .extend_ttl(key, PERSISTENT_BUMP_THRESHOLD, PERSISTENT_BUMP_AMOUNT);
}

/// Read configuration, including realized interest after redemption.
pub fn config(env: &Env, id: u64) -> Option<YieldBearingEscrowConfig> {
    let key = Key::BlendConfig(id);
    let value = env.storage().persistent().get(&key);
    if value.is_some() {
        bump(env, &key);
    }
    value
}

/// Whether `pool` has been isolated by an emergency detach (issue #597).
pub fn is_pool_detached(env: &Env, pool: &Address) -> bool {
    let key = Key::DetachedPool(pool.clone());
    let detached = env.storage().persistent().has(&key);
    if detached {
        bump(env, &key);
    }
    detached
}

/// Isolate `pool`: no further supply reaches it and redemptions stop calling
/// it. The caller is responsible for authorization. Returns `false` when the
/// pool was already detached.
pub fn detach_pool(env: &Env, pool: &Address) -> bool {
    let key = Key::DetachedPool(pool.clone());
    if env.storage().persistent().has(&key) {
        return false;
    }
    env.storage()
        .persistent()
        .set(&key, &env.ledger().sequence());
    bump(env, &key);
    true
}

/// Total principal of positions written off `pool` for `token` after it was detached.
/// Those positions were settled from the contract's primary reserves.
pub fn stranded_principal(env: &Env, pool: &Address, token: &Address) -> i128 {
    let key = Key::StrandedPrincipal(pool.clone(), token.clone());
    let principal: Option<i128> = env.storage().persistent().get(&key);
    if principal.is_some() {
        bump(env, &key);
    }
    principal.unwrap_or(0)
}

/// Re-attach a previously detached `pool` (issue #842). The caller is
/// responsible for authorization. Returns `false` when the pool was not
/// detached.
pub fn reattach_pool(env: &Env, pool: &Address) -> bool {
    let key = Key::DetachedPool(pool.clone());
    if !env.storage().persistent().has(&key) {
        return false;
    }
    env.storage().persistent().remove(&key);
    true
}

/// Decrement the stranded principal of `pool` for `token` by `amount` recovered funds
/// (issue #842). Returns the remaining stranded principal, or `None` when
/// `amount` exceeds what is currently stranded.
pub fn reconcile_stranded(env: &Env, pool: &Address, token: &Address, amount: i128) -> Option<i128> {
    let key = Key::StrandedPrincipal(pool.clone(), token.clone());
    let remaining = stranded_principal(env, pool, token).checked_sub(amount)?;
    if remaining < 0 {
        return None;
    }
    if remaining == 0 {
        env.storage().persistent().remove(&key);
    } else {
        env.storage().persistent().set(&key, &remaining);
        bump(env, &key);
    }
    Some(remaining)
}

/// Called only after the parent escrow verifies Created status and both auths.
pub fn configure(env: &Env, id: u64, value: YieldBearingEscrowConfig) {
    if value.lending_pool_contract != value.b_token_address
        || value.lending_pool_contract == env.current_contract_address()
        || value.yield_recipient == env.current_contract_address()
        || value.accrued_yield_stroops != 0
        || config(env, id).is_some()
    {
        fail(env, BlendYieldError::InvalidConfig);
    }
    env.storage()
        .persistent()
        .set(&Key::BlendConfig(id), &value);
    bump(env, &Key::BlendConfig(id));
}

/// Map a [`BlendLendingPool`] adapter error onto this module's error space.
fn adapter<T>(env: &Env, result: Result<T, crate::EscrowError>) -> T {
    result.unwrap_or_else(|error| match error {
        crate::EscrowError::MathOverflow => fail(env, BlendYieldError::MathOverflow),
        _ => fail(env, BlendYieldError::InvalidPool),
    })
}

/// Supply only this escrow's actual deposit. Never borrows or supplies collateral.
/// An unconfigured escrow retains the existing custody behavior.
///
/// Returns `Ok(true)` only when the deposit was actually supplied to the
/// pool, and `Ok(false)` when it stayed in escrow custody (unconfigured or
/// detached pool), so callers only arm stake-specific guards for real
/// positions (issue #831).
pub fn fund(env: &Env, id: u64, asset: &Address, amount: i128) -> Result<bool, EscrowError> {
    let Some(cfg) = config(env, id) else { return Ok(false) };
    if is_pool_detached(env, &cfg.lending_pool_contract) {
        // A detached pool never receives new funds; the deposit stays in the
        // escrow's own custody (issue #597).
        env.events().publish(
            (symbol_short!("escrow"), symbol_short!("bl_skip"), id),
            amount,
        );
        return Ok(false);
    }
    let key = Key::BlendPosition(id);
    if env.storage().persistent().has(&key) {
        fail(env, BlendYieldError::AlreadyFunded);
    }
    if amount <= 0 {
        fail(env, BlendYieldError::InvalidConfig);
    }
    // All pool interaction goes through the single Blend adapter, which
    // verifies position/balance deltas and revokes any allowance afterwards.
    let (index, _) = adapter(env, blend::reserve_of(env, &cfg.lending_pool_contract, asset));
    let shares = adapter(
        env,
        BlendLendingPool::supply_to_pool(env, &cfg.lending_pool_contract, asset, amount),
    );
    env.storage().persistent().set(
        &key,
        &Position {
            token: asset.clone(),
            index,
            shares,
            principal: amount,
        },
    );
    bump(env, &key);
    checkpoint::stake(env, &cfg.lending_pool_contract, id, shares)
        .unwrap_or_else(|error| checkpoint_fail(env, error));
    env.events().publish(
        (symbol_short!("escrow"), symbol_short!("bl_supply"), id),
        (amount, shares),
    );
    Ok(true)
}

/// Return the entire position to custody before ANY payout for this escrow.
///
/// A partial settlement exits lending once; remaining principal stays liquid.
/// Interest is measured from the received token delta, never a quoted APR.
/// Retains a zero-share tombstone so funding cannot be replayed.
pub fn redeem(env: &Env, id: u64) {
    let key = Key::BlendPosition(id);
    let Some(mut position): Option<Position> = env.storage().persistent().get(&key) else {
        return;
    };
    bump(env, &key);
    if position.shares == 0 {
        return;
    }
    // Flash loan protection (issue #594): the staked position can not be
    // redeemed (withdrawn or yield-claimed) in the ledger it was deposited.
    crate::flash_loan_guard::enforce_staked_withdrawal(env, id);
    let mut cfg = config(env, id).unwrap_or_else(|| fail(env, BlendYieldError::InvalidConfig));
    if is_pool_detached(env, &cfg.lending_pool_contract) {
        // Never call a detached pool: write the position off and let the
        // caller settle principal from the contract's primary reserves.
        let stranded_key = Key::StrandedPrincipal(cfg.lending_pool_contract.clone(), position.token.clone());
        let stranded = checked(
            env,
            stranded_principal(env, &cfg.lending_pool_contract, &position.token).checked_add(position.principal),
        );
        env.storage().persistent().set(&stranded_key, &stranded);
        bump(env, &stranded_key);
        checkpoint::unstake(env, &cfg.lending_pool_contract, id, position.shares)
            .unwrap_or_else(|error| checkpoint_fail(env, error));
        position.shares = 0;
        env.storage().persistent().set(&key, &position);
        env.events().publish(
            (symbol_short!("escrow"), symbol_short!("bl_strand"), id),
            position.principal,
        );
        return;
    }
    let owner = env.current_contract_address();
    let pool = &cfg.lending_pool_contract;
    let (index, rate) = adapter(env, blend::reserve_of(env, pool, &position.token));
    if index != position.index {
        fail(env, BlendYieldError::InvalidPool);
    }
    let quoted = checked(env, underlying(position.shares, rate));
    if quoted < position.principal {
        fail(env, BlendYieldError::PrincipalShortfall);
    }
    let previous = adapter(env, blend::supply_shares(env, pool, index));
    if previous < position.shares {
        fail(env, BlendYieldError::InvalidPool);
    }
    let received = adapter(
        env,
        BlendLendingPool::withdraw_from_pool(env, pool, &position.token, position.shares),
    );
    let burnt = checked(
        env,
        previous.checked_sub(adapter(env, blend::supply_shares(env, pool, index))),
    );
    if burnt != position.shares {
        fail(env, BlendYieldError::InvalidPool);
    }
    if received < position.principal {
        fail(env, BlendYieldError::PrincipalShortfall);
    }
    let token = token::Client::new(env, &position.token);
    let interest = checked(env, received.checked_sub(position.principal));
    checkpoint::unstake(env, &cfg.lending_pool_contract, id, position.shares)
        .unwrap_or_else(|error| checkpoint_fail(env, error));
    position.shares = 0;
    env.storage().persistent().set(&key, &position);
    cfg.accrued_yield_stroops = interest;
    let config_key = Key::BlendConfig(id);
    env.storage().persistent().set(&config_key, &cfg);
    bump(env, &config_key);
    if interest > 0 {
        token.transfer(&owner, &cfg.yield_recipient, &interest);
    }
    env.events().publish(
        (symbol_short!("escrow"), symbol_short!("bl_redeem"), id),
        (position.principal, interest),
    );
}
