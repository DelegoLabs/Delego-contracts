//! Delego Permissions Contract
//! Spending limits, delegated authority, and time-locked allowance decrements
//!
//! # Error code allocation
//!
//! Numeric error codes are `u32` values surfaced over the bridge, so every
//! contract must own a disjoint numeric block. The current allocation is:
//!
//! | Contract          | Range      |
//! |-------------------|------------|
//! | `EscrowError`     | 1000-1999  |
//! | `PermissionError` | 2000-2999  |
//! | `ReputationError` | 3000-3999  |
//! | `DelegationError` | 4000-4999  |
//! | `MarketplaceError` | 5000-5999 |
//!
//! `PermissionError` keeps its historical status-code style by adding the
//! allocation base (`2000`) to each legacy value (e.g. `ParentNotFound`
//! moves from `404` to `2404`). Within the same block, `MultiSigError` owns
//! `2601..=2607`, `RecoveryError` `2701..=2711` and `TicketError` `2801..=2807`.
//! The unit tests below enforce that every `PermissionError` discriminant is
//! inside the contract's range and that the documented ranges are pairwise
//! disjoint.

// Contract crates compile as no_std for release and wasm builds, but keep std
// enabled during testing so dev-dependencies and test assertions operate normally.
// This exact conditional form must be consistent across all workspace contract crates.
#![cfg_attr(not(test), no_std)]
#![allow(clippy::too_many_arguments)]
#![warn(missing_docs)]
mod crypto;
mod scope;
/// Multi-signature approval management (issue #687).
pub mod multisig;
/// Guardian-quorum account recovery (issue #686).
pub mod recovery;
mod recurring_quota;
/// Gas fee sponsorship quota and deduction logic (issues #689, #752).
pub mod sponsorship;
/// Ephemeral, bounded spend tickets (issue #688).
pub mod tickets;
pub use crypto::{
    verify_passkey_signature, verify_passkey_signature_compressed,
    verify_passkey_signature_flexible,
};
pub use multisig::{MultiSigConfig, MultiSigError, MultiSigProposal};
pub use recovery::{RecoveryError, RecoveryRequest};
pub use recurring_quota::RecurringQuotaConfig;
pub use sponsorship::{GasSponsorshipQuota, SponsorshipDataKey, SponsorshipPolicy};
pub use tickets::{SpendTicket, TicketDataKey, TicketError};
pub use scope::{validate as validate_operation_scope, OperationScope};

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, xdr::ToXdr, Address, BytesN,
    Env, Symbol, Vec,
};

const _PERM: Symbol = symbol_short!("PERM");
const _PENDING_DEC: Symbol = symbol_short!("PEND_DEC");

/// Contract name and semver for backend compatibility checks.
/// Soroban Symbol only allows [a-zA-Z0-9_], so hyphens/dots are replaced with underscores.
pub const CONTRACT_NAME: &str = "delego_perms";
pub const CONTRACT_SEMVER: &str = "0_1_0";

/// Computes the canonical, version-bound domain separator for this contract
/// deployment.
///
/// The separator binds signed meta-transaction payloads to both the concrete
/// contract address and the contract's semver string, so a signature produced
/// against one deployment/version cannot be replayed against another after a
/// WASM upgrade (issue: strict domain separator hash invalidation).
///
/// Layout: `sha256( contract_address_xdr || "PERM_V2" || semver_xdr )`.
pub fn compute_versioned_domain_separator(env: &Env) -> BytesN<32> {
    let mut payload = soroban_sdk::Bytes::new(env);
    payload.append(&env.current_contract_address().to_xdr(env));
    payload.append(&symbol_short!("PERM_V2").to_xdr(env));
    payload.append(&Symbol::new(env, CONTRACT_SEMVER).to_xdr(env));
    env.crypto().sha256(&payload).into()
}

/// Builds the exact byte string a delegate signs for a relayed spend: the
/// versioned domain separator followed by the XDR-encoded message. Binding
/// the separator into the signed payload is what makes signatures strictly
/// version-scoped.
///
/// Reads `env.current_contract_address()`, so it must be evaluated in the
/// permissions contract's context. Off-chain signers and tests should wrap
/// the call in `env.as_contract(&permissions_contract_id, || ...)` (#690).
pub fn relayed_spend_signing_payload(
    env: &Env,
    message: &RelayedSpendMessage,
) -> soroban_sdk::Bytes {
    let mut payload = soroban_sdk::Bytes::new(env);
    payload.append(&compute_versioned_domain_separator(env).into());
    payload.append(&message.clone().to_xdr(env));
    payload
}

/// Builds the exact byte string a delegate's relayer key signs for a
/// multi-channel spend: the versioned domain separator followed by the
/// XDR-encoded [`ChannelRelayedSpendMessage`] (#848). Like
/// [`relayed_spend_signing_payload`], this binds channel signatures to a
/// single deployment and contract version so they cannot be replayed across
/// deployments or after an upgrade.
///
/// Must be evaluated in the permissions contract's context.
pub fn channel_spend_signing_payload(
    env: &Env,
    message: &ChannelRelayedSpendMessage,
) -> soroban_sdk::Bytes {
    let mut payload = soroban_sdk::Bytes::new(env);
    payload.append(&compute_versioned_domain_separator(env).into());
    payload.append(&message.clone().to_xdr(env));
    payload
}

/// Checks that a session key is still within its absolute timestamp window.
///
/// Called on every delegate execution path before any spend is permitted
/// (issue #566). Using `env.ledger().timestamp()` rather than the ledger
/// sequence number gives an absolute wall-clock bound that cannot be stretched
/// by validators choosing to close ledgers slowly.
///
/// # Errors
/// Returns [`PermissionError::SessionExpired`] when
/// `current_timestamp >= session.expires_at`, i.e. the wall-clock deadline
/// has been reached or passed.
pub fn verify_session_active(
    session: &SessionKeyConfig,
    current_timestamp: u64,
) -> Result<(), PermissionError> {
    if current_timestamp >= session.expires_at {
        return Err(PermissionError::SessionExpired);
    }
    Ok(())
}

/// Maximum number of merchant addresses allowed in a permission's whitelist.
/// Prevents overly large merchant lists from increasing storage and execution
/// costs unexpectedly.
pub const MAX_MERCHANTS_PER_PERMISSION: u32 = 25;

/// Maximum number of entrypoint symbols allowed in a single permission's
/// `ScopedPermissionConfig` (issue #369). Mirrors
/// [`MAX_MERCHANTS_PER_PERMISSION`]: a scope is a deliberately short list of
/// pre-authorized function signatures, and the bound keeps the per-spend
/// membership scan's cost predictable.
pub const MAX_FUNCTIONS_PER_PERMISSION: u32 = 10;

/// Maximum number of entries retained in a single (owner, delegate) pair's
/// audit log. Once exceeded, the oldest entry is dropped on each append so
/// long-lived permissions don't accrue unbounded storage.
pub const MAX_AUDIT_ENTRIES: u32 = 200;
/// Maximum number of audit entries returned by one page query.
pub const MAX_AUDIT_PAGE_SIZE: u32 = 20;
/// Upper bound on the velocity limit's minimum-spend-interval, in ledgers.
/// At ~5s per ledger this is roughly one year; anything above this would
/// effectively disable spending forever with no clear signal, so it is
/// rejected outright.
pub const MAX_VELOCITY_INTERVAL: u32 = 6_307_200;
/// Upper bound on the optional wall-clock velocity floor, in seconds (one
/// year), mirroring `MAX_VELOCITY_INTERVAL` for the timestamp dimension.
pub const MAX_VELOCITY_INTERVAL_SECS: u64 = 31_536_000;
/// Upper bound on the rolling spend window, in ledgers (~one year), mirroring
/// `MAX_VELOCITY_INTERVAL` (issue #368).
pub const MAX_ROLLING_WINDOW_LEDGERS: u32 = 6_307_200;
/// Maximum lifetime for an ephemeral session key (about one hour at five seconds per ledger).
pub const MAX_SESSION_WINDOW_LEDGERS: u32 = 720;
/// Default allowance-decrease timelock in seconds (24 hours).
pub const DEFAULT_DECREASE_TIMELOCK_SECS: u64 = 86_400;
/// Maximum configurable allowance-decrease timelock (30 days).
pub const MAX_DECREASE_TIMELOCK_SECS: u64 = 2_592_000;
pub const MAX_SWEEP_BATCH_SIZE: u32 = 50;
pub const MAX_SWEEP_BATCH: u32 = MAX_SWEEP_BATCH_SIZE;
/// Maximum relayer fee in basis points (100 bps = 1.00% maximum tip, issue #370).
pub const MAX_RELAYER_FEE_BPS: u32 = 100;
/// Maximum absolute relayer fee in stroops (10_000_000 stroops = 1 XLM, issue #370).
pub const MAX_ABSOLUTE_RELAYER_STROOPS: i128 = 10_000_000;
/// Number of ledgers a permission must be expired before it can be pruned by a keeper (issue #374).
pub const PRUNE_EXPIRATION_THRESHOLD_LEDGERS: u32 = 100_000;
/// Maximum depth of a parent-delegation hierarchy. A child permission's
/// `depth_level` must be strictly less than this value to be created.
pub const MAX_HIERARCHY_DEPTH: u32 = 3;

/// Validates that a bitmask sub-delegation is strictly narrower than its parent.
///
/// Each set bit represents a permission. The child must not introduce a bit the
/// parent lacks, and it must relinquish at least one parent bit. The active
/// contract models function scopes with [`ScopedPermissionConfig`], whose
/// lineage is enforced separately at spend time; this helper preserves the
/// issue #571 bitmask contract for integrations that encode scopes as `u32`.
pub fn validate_sub_delegation(parent_scope: u32, sub_scope: u32) -> Result<(), PermissionError> {
    if (parent_scope & sub_scope) != sub_scope || parent_scope == sub_scope {
        return Err(PermissionError::ExceedsParentLimit);
    }
    Ok(())
}

/// Window, in ledgers, granted to a multi-owner grant's co-signers to approve a
/// queued spend: 17,280 ledgers is ~24 hours at a 5 s average close time
/// (issue #377).
pub const SPEND_PROPOSAL_TTL_LEDGERS: u32 = 17_280;
/// Maximum number of queued spend proposals a single delegate may keep open at
/// once (issue #377). Bounds the per-delegate queue index and stops a delegate
/// from parking a backlog it has no way to settle.
pub const MAX_PENDING_SPEND_PROPOSALS: u32 = 5;

/// TTL threshold for persistent storage keys (~10 days at 5s ledger interval).
/// Keys with TTL below this threshold will have their TTL extended on mutation/read.
pub const PERMISSION_TTL_THRESHOLD: u32 = 172_800;

/// TTL bump amount for persistent storage keys (~30 days at 5s ledger interval).
/// Active permissions are bumped by this amount on each mutation/read to prevent
/// archival/eviction.
pub const PERMISSION_TTL_BUMP: u32 = 518_400;

/// Default grace period (in seconds) granted to merchants verified under an
/// older verification policy when the required attestation count increases.
pub const DEFAULT_VERIFICATION_GRACE_PERIOD_SECS: u64 = 2_592_000;
/// Maximum configurable verification grace period (30 days).
pub const MAX_VERIFICATION_GRACE_PERIOD_SECS: u64 = 2_592_000;

/// TTL threshold for instance storage keys (~10 days at 5s ledger interval).
/// Instance keys with TTL below this threshold will have their TTL extended.
pub const INSTANCE_TTL_THRESHOLD: u32 = 172_800;

/// TTL bump amount for instance storage keys (~30 days at 5s ledger interval).
/// Active instance keys are bumped by this amount to prevent archival/eviction.
pub const INSTANCE_TTL_BUMP: u32 = 518_400;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
/// Errors returned by permission operations.
#[allow(missing_docs)]
pub enum PermissionError {
    /// No permission record found for this owner/delegate pair
    PermissionNotFound = 2302,
    NotFound = 2001,
    /// Permission has expired
    Expired = 2002,
    /// Amount exceeds per-transaction limit
    ExceedsPerTxLimit = 2003,
    /// Amount exceeds remaining total allowance
    ExceedsTotalLimit = 2004,
    /// Merchant is not in the allowed merchants list
    MerchantNotAllowed = 2005,
    /// Caller is not authorized (not the owner)
    Unauthorized = 2006,
    /// Invalid parameter (zero limit, etc.)
    InvalidParam = 2007,
    /// Permission is currently paused
    PermissionPaused = 2008,
    /// Permission is already paused
    AlreadyPaused = 2009,
    /// Permission is already active
    AlreadyActive = 2010,
    /// New grants are globally paused by admin
    GrantsPaused = 2011,
    /// No relayer signing key registered for this delegate
    RelayerKeyNotSet = 2012,
    /// Relayer-submitted nonce does not match the delegate's expected next nonce
    InvalidNonce = 2013,
    /// Relayer-submitted signature has expired
    SignatureExpired = 2014,
    /// A live permission already exists; use `re_grant` to replace it explicitly (issue #51)
    AlreadyGranted = 2015,
    /// Owner and delegate cannot be the same address
    SelfDelegationNotAllowed = 2401,
    /// Fewer valid owner signatures were provided than the configured threshold
    InsufficientSignatures = 2402,
    /// Metadata schema is not in the approved schema registry
    UnknownSchema = 2403,
    /// Referenced parent permission was not found
    ParentNotFound = 2404,
    /// Child limits exceed what the parent permission can back
    ExceedsParentLimit = 2405,
    /// Spend rejected because the velocity (min interval) limit has not elapsed
    VelocityLimitExceeded = 2406,
    /// sweep_inactive called before admin has configured an inactivity threshold
    InactivityThresholdNotSet = 2407,
    /// A pending allowance decrease already exists for this delegation
    PendingDecreaseExists = 2408,
    /// Time-lock on pending allowance decrease has not elapsed yet
    TimeLockActive = 2409,
    /// Decrease would drop the allowance limit below what has already been spent
    LimitBelowSpent = 2410,
    /// A multi-owner spend accumulation would overflow or exceed the
    /// permission's total allowance
    ExceedsAllowance = 2411,
    /// A grant's `expires_at_ledger = ledger_sequence + ttl_ledgers`
    /// computation would overflow `u32`, so no valid expiry ledger can be
    /// represented. Returned instead of an arithmetic overflow panic.
    InvalidExpiry = 2412,
    /// Nonce cancellation targets a nonce that was already consumed or
    /// would overflow the nonce counter (issue #297)
    NonceAlreadyUsed = 2413,
    /// Spend attempted before the grant's `not_before_ledger` activation ledger
    GrantNotYetActive = 2414,
    /// Spend attempted outside the delegation's configured business-hour /
    /// day-of-week `TimeWindowRestriction` (issue #315)
    OutsideAuthorizedWindow = 2415,
    /// Relayer-submitted signature was created for an earlier execution epoch
    StaleEpoch = 2416,
    /// The invoked contract entrypoint is outside the delegation's
    /// `ScopedPermissionConfig`: either the caller named a target contract
    /// that is not the scoped one, named a function that is not in
    /// `allowed_function_symbols`, or (for a scoped grant) did not state the
    /// invocation at all. Scoping fails closed (issue #369).
    UnauthorizedFunction = 2417,
    /// Admin-gated call made before `set_admin` has ever been called
    NotInitialized = 2500,
    /// Allowance sweep targeted a delegation that is still live
    DelegationNotExpired = 2427,
    /// A child permission would exceed the supported two-hop delegation depth.
    MaxDelegationDepthExceeded = 2428,
    /// Merchant's verification is below the currently required policy
    /// threshold and the grace period has elapsed.
    VerificationBelowPolicy = 2429,
    /// Merchant's verification is below the currently required policy
    /// threshold but still within the grace period.
    VerificationGracePeriod = 2430,
    /// No queued spend proposal exists for the supplied proposal id (issue #377)
    ProposalNotFound = 2418,
    /// The queued spend proposal already settled and cannot be acted on again
    ProposalAlreadyExecuted = 2419,
    /// The queued spend proposal's 24-hour co-signing window has closed
    ProposalExpired = 2420,
    /// This owner has already co-signed the queued spend proposal
    ProposalAlreadyApproved = 2421,
    /// The delegate holds no multi-owner (quorum) grant to queue a spend against
    NoMultiOwnerGrant = 2422,
    /// The delegate holds more than one multi-owner grant, so a queued spend
    /// could not be attributed to a single quorum
    AmbiguousMultiOwnerGrant = 2423,
    /// The delegate already has `MAX_PENDING_SPEND_PROPOSALS` queued spends
    TooManyPendingProposals = 2424,
    /// Ephemeral session keys cannot use relayer-based spend entrypoints.
    EphemeralRelayerUnsupported = 2425,
    /// The relayer address has been frozen by an admin; all delegated spends
    /// submitted by this relayer are blocked until the freeze is lifted.
    RelayerFrozen = 2426,
    /// Secp256r1 (P-256) signature verification failed: the signature does not
    /// match the message digest for the given public key, or the public key is
    /// not a valid point on the curve.
    InvalidSignature = 2431,
    /// Session key timestamp expiration has passed (`current_timestamp >= session.expires_at`).
    /// Distinct from `Expired` (ledger-sequence expiry) so callers can distinguish
    /// between the two expiration dimensions (issue #566).
    SessionExpired = 2432,
    /// A grant was requested with `ttl_ledgers == 0`, which would create an
    /// immediately expired permission (issue #10).
    InvalidTtl = 2433,
}

impl PermissionError {
    /// Alias used by operation-scope checks. Soroban's error ABI is limited to
    /// the existing 50 variants, so this preserves the published error code
    /// while giving callers a scope-specific name.
    #[allow(non_upper_case_globals)]
    pub const UnauthorizedScope: Self = Self::UnauthorizedFunction;
}

/// Epoch period for allowance reset logic.
/// Controls how frequently the spent counter resets based on ledger time.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Epoch {
    /// Reset spent daily (every ledger day)
    Daily,
    /// Reset spent weekly (every 7 ledger days)
    Weekly,
    /// Reset spent monthly (every 30 ledgers, roughly)
    Monthly,
}

#[cfg(test)]
mod error_code_tests {
    use super::PermissionError;

    const ERROR_CODE_RANGES: &[(&str, u32, u32)] = &[
        ("EscrowError", 1000, 1999),
        ("PermissionError", 2000, 2999),
        ("ReputationError", 3000, 3999),
        ("DelegationError", 4000, 4999),
        ("MarketplaceError", 5000, 5999),
    ];

    const PERMISSION_ERROR_CODES: &[u32] = &[
        PermissionError::PermissionNotFound as u32,
        PermissionError::NotFound as u32,
        PermissionError::Expired as u32,
        PermissionError::ExceedsPerTxLimit as u32,
        PermissionError::ExceedsTotalLimit as u32,
        PermissionError::MerchantNotAllowed as u32,
        PermissionError::Unauthorized as u32,
        PermissionError::InvalidParam as u32,
        PermissionError::PermissionPaused as u32,
        PermissionError::AlreadyPaused as u32,
        PermissionError::AlreadyActive as u32,
        PermissionError::GrantsPaused as u32,
        PermissionError::RelayerKeyNotSet as u32,
        PermissionError::InvalidNonce as u32,
        PermissionError::SignatureExpired as u32,
        PermissionError::AlreadyGranted as u32,
        PermissionError::SelfDelegationNotAllowed as u32,
        PermissionError::InsufficientSignatures as u32,
        PermissionError::UnknownSchema as u32,
        PermissionError::ParentNotFound as u32,
        PermissionError::ExceedsParentLimit as u32,
        PermissionError::VelocityLimitExceeded as u32,
        PermissionError::InactivityThresholdNotSet as u32,
        PermissionError::PendingDecreaseExists as u32,
        PermissionError::TimeLockActive as u32,
        PermissionError::LimitBelowSpent as u32,
        PermissionError::ExceedsAllowance as u32,
        PermissionError::InvalidExpiry as u32,
        PermissionError::NonceAlreadyUsed as u32,
        PermissionError::GrantNotYetActive as u32,
        PermissionError::OutsideAuthorizedWindow as u32,
        PermissionError::StaleEpoch as u32,
        PermissionError::UnauthorizedFunction as u32,
        PermissionError::NotInitialized as u32,
        PermissionError::DelegationNotExpired as u32,
        PermissionError::MaxDelegationDepthExceeded as u32,
        PermissionError::VerificationBelowPolicy as u32,
        PermissionError::VerificationGracePeriod as u32,
        PermissionError::ProposalNotFound as u32,
        PermissionError::ProposalAlreadyExecuted as u32,
        PermissionError::ProposalExpired as u32,
        PermissionError::ProposalAlreadyApproved as u32,
        PermissionError::NoMultiOwnerGrant as u32,
        PermissionError::AmbiguousMultiOwnerGrant as u32,
        PermissionError::TooManyPendingProposals as u32,
        PermissionError::EphemeralRelayerUnsupported as u32,
        PermissionError::RelayerFrozen as u32,
        PermissionError::InvalidSignature as u32,
        PermissionError::SessionExpired as u32,
        PermissionError::InvalidTtl as u32,
    ];

    /// Compile-time completeness guard: this `match` has no wildcard arm, so
    /// adding a `PermissionError` variant breaks the build until it is also
    /// added here and to `PERMISSION_ERROR_CODES` (issue #691).
    #[allow(dead_code)]
    fn exhaustive_permission_error_guard(err: PermissionError) -> u32 {
        use PermissionError::*;
        match err {
            PermissionNotFound
            | NotFound
            | Expired
            | ExceedsPerTxLimit
            | ExceedsTotalLimit
            | MerchantNotAllowed
            | Unauthorized
            | InvalidParam
            | PermissionPaused
            | AlreadyPaused
            | AlreadyActive
            | GrantsPaused
            | RelayerKeyNotSet
            | InvalidNonce
            | SignatureExpired
            | AlreadyGranted
            | SelfDelegationNotAllowed
            | InsufficientSignatures
            | UnknownSchema
            | ParentNotFound
            | ExceedsParentLimit
            | VelocityLimitExceeded
            | InactivityThresholdNotSet
            | PendingDecreaseExists
            | TimeLockActive
            | LimitBelowSpent
            | ExceedsAllowance
            | InvalidExpiry
            | NonceAlreadyUsed
            | GrantNotYetActive
            | OutsideAuthorizedWindow
            | StaleEpoch
            | UnauthorizedFunction
            | NotInitialized
            | DelegationNotExpired
            | MaxDelegationDepthExceeded
            | VerificationBelowPolicy
            | VerificationGracePeriod
            | ProposalNotFound
            | ProposalAlreadyExecuted
            | ProposalExpired
            | ProposalAlreadyApproved
            | NoMultiOwnerGrant
            | AmbiguousMultiOwnerGrant
            | TooManyPendingProposals
            | EphemeralRelayerUnsupported
            | RelayerFrozen
            | InvalidSignature
            | SessionExpired
            | InvalidTtl => err as u32,
        }
    }

    #[test]
    fn permission_error_codes_are_unique_and_in_reserved_range() {
        // 50 = every `PermissionError` variant, each listed exactly once.
        // `exhaustive_permission_error_guard` above fails to compile if a new
        // variant is added without being accounted for here (issue #691).
        assert_eq!(PERMISSION_ERROR_CODES.len(), 50);
        for code in PERMISSION_ERROR_CODES {
            assert!(
                (2001..=2500).contains(code),
                "PermissionError code {} is outside 2001..=2500",
                code
            );
        }

        let permission_range = ERROR_CODE_RANGES
            .iter()
            .find(|entry| entry.0 == "PermissionError")
            .expect("PermissionError range must be declared");
        let (start, end) = (permission_range.1, permission_range.2);

        for (i, code) in PERMISSION_ERROR_CODES.iter().enumerate() {
            assert!(
                (start..=end).contains(code),
                "PermissionError code {} is outside the allocated range {}-{}",
                code,
                start,
                end
            );
            assert!(
                !PERMISSION_ERROR_CODES[..i].contains(code),
                "duplicate PermissionError code {}",
                code
            );
        }
    }

    #[test]
    fn error_code_ranges_are_disjoint() {
        for (i, &(name_i, start_i, end_i)) in ERROR_CODE_RANGES.iter().enumerate() {
            for &(name_j, start_j, end_j) in ERROR_CODE_RANGES.iter().skip(i + 1) {
                assert!(
                    end_i < start_j || end_j < start_i,
                    "error code ranges overlap: {} ({}-{}) and {} ({}-{})",
                    name_i,
                    start_i,
                    end_i,
                    name_j,
                    start_j,
                    end_j
                );
            }
        }
    }
}

/// Validates that a relayer fee does not exceed both the absolute cap (1 XLM)
/// and proportional cap (1% / 100 BPS of the spend amount), preventing rogue
/// relayers from draining a delegator's allowance via excessive tip manipulation (issue #370).
///
/// Returns `Ok(())` if the fee is within safety boundaries, or
/// `Err(PermissionError::InvalidParam)` if `relayer_fee` is negative,
/// exceeds `MAX_ABSOLUTE_RELAYER_STROOPS`, or exceeds `MAX_RELAYER_FEE_BPS`
/// proportion of `spend_amount`.
pub fn validate_relayer_fee(spend_amount: i128, relayer_fee: i128) -> Result<(), PermissionError> {
    if relayer_fee < 0 || relayer_fee > MAX_ABSOLUTE_RELAYER_STROOPS {
        return Err(PermissionError::InvalidParam);
    }
    let max_proportional = spend_amount
        .checked_mul(MAX_RELAYER_FEE_BPS as i128)
        .ok_or(PermissionError::InvalidParam)?;
    let max_proportional = max_proportional / 10_000;
    if relayer_fee > max_proportional {
        return Err(PermissionError::InvalidParam);
    }
    Ok(())
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
/// The current state of a permission.
#[allow(missing_docs)]
pub enum PermissionStatus {
    Active,
    Paused,
    Revoked,
    Expired,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
/// Ledger-bounded activation window for a permission grant.
///
/// A spend is only permitted while
/// `not_before_ledger <= current_ledger <= not_after_ledger`.
#[allow(missing_docs)]
pub struct ActiveWindow {
    pub not_before_ledger: u32,
    pub not_after_ledger: u32,
}

/// Spend limit and inclusive ledger expiry for an ephemeral delegated session key.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct SessionKeyConfig {
    pub session_key: Address,
    pub max_spend_per_session: i128,
    pub valid_until_ledger: u32,
    /// Bitmask of operations this session key may invoke.
    pub granted_scopes: u32,
    /// Absolute UNIX timestamp (seconds) after which the session is invalid.
    /// Every authorization checks `env.ledger().timestamp() < expires_at`
    /// before any spend is permitted (issue #566).
    pub expires_at: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
struct EphemeralSessionState {
    config: SessionKeyConfig,
    spent: i128,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
/// A record describing a delegated permission from an owner to a delegate.
#[allow(missing_docs)]
pub struct PermissionRecord {
    pub owner: Address,
    pub delegate: Address,
    pub limit_total: i128,
    pub spent: i128,
    pub limit_per_tx: i128,
    pub allowed_merchants: Vec<Address>,
    pub status: PermissionStatus,
    pub expires_at_ledger: u32,
    pub created_at: u64,
    /// Ledger at which this grant becomes spendable. `0` means immediately
    /// active (the pre-existing behaviour).
    pub not_before_ledger: u32,
    /// Ledger after which this grant is no longer spendable.
    pub not_after_ledger: u32,
    /// Epoch period for allowance reset logic. When a spend crosses an epoch
    /// boundary, the spent counter resets to 0.
    pub epoch: Epoch,
    /// Ledger sequence number at which the spent counter was last reset,
    /// used to determine when to reset based on the epoch period.
    pub last_reset_ledger: u32,
    /// Owner half of the parent permission's `(owner, delegate)` key, for
    /// permissions created via `grant_child`. `None` for top-level grants.
    pub parent_owner: Option<Address>,
    /// Delegate half of the parent permission's `(owner, delegate)` key,
    /// for permissions created via `grant_child`. `None` for top-level
    /// grants. Together with `parent_owner`, this forms the reference the
    /// issue describes as `parent_permission`.
    pub parent_delegate: Option<Address>,
}
/// Metadata describing a permission's position in a delegation hierarchy.
///
/// `root_owner` is the top-level owner of the chain, `parent_permission_id`
/// is reserved for callers that key permissions by id (currently `None`),
/// and `depth_level` is the number of parent hops above this permission
/// (top-level grants have `depth_level == 0`).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HierarchyMetadata {
    pub root_owner: Address,
    pub parent_permission_id: Option<u64>,
    pub depth_level: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
/// Version of the execution context for relayed spends on a permission.
pub struct EpochConfig {
    pub current_epoch: u32,
    pub epoch_started_ledger: u32,
}

/// Restricts a delegated permission to a single target contract and an
/// explicit allowlist of contract entrypoints (issue #369).
///
/// Amounts and merchant addresses alone do not describe *what* a delegate is
/// allowed to do. This config lets an owner say "this agent may only ever call
/// `fund` on this one escrow contract" and have the permission contract refuse
/// every other entrypoint, including ones the target contract exposes but the
/// owner never intended to hand over.
///
/// A scope is attached to a `(owner, delegate)` pair and lives in its own
/// storage slot (`DataKey::PermissionScope`) rather than inside
/// [`PermissionRecord`]. That keeps `PermissionRecord`'s serialized shape
/// untouched — permissions granted before this feature keep loading — and
/// mirrors how [`MerchantAllowlist`] (issue #296) stores the optional
/// seller-specific allowlist beside the record. The absence of a scope means
/// the delegation is unscoped and behaves exactly as it did before.
///
/// Semantics are enforced by `can_spend_scoped` / `execute_spend_scoped`:
/// - `target_contract` must equal the contract the invocation names.
/// - `invoked_function` must appear in `allowed_function_symbols`.
/// - Both must be supplied; a scoped grant cannot be spent through the
///   unscoped entrypoints, so the check can never be skipped by omitting it.
///
/// `allowed_function_symbols` is bounded by `MAX_FUNCTIONS_PER_PERMISSION` and
/// must be non-empty and duplicate-free.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedPermissionConfig {
    pub target_contract: Address,
    pub allowed_function_symbols: Vec<Symbol>,
}

/// Emitted when a delegation's function scope is set, replaced, or cleared
/// (issue #369). `target_contract` is `None` when a scope is cleared, since a
/// cleared scope names no target contract.
#[contracttype]
#[derive(Clone, Debug)]
pub struct PermissionScopeUpdatedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub target_contract: Option<Address>,
    pub function_count: u32,
}

/// A delegation permission jointly controlled by multiple owners (issue #326).
///
/// Spends require signatures from at least `threshold` of `owners`. Keyed in
/// storage by `(owners[0], delegate)` — see `DataKey::MultiPermission`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct MultiOwnerPermission {
    pub owners: Vec<Address>,
    pub threshold: u32,
    pub delegate: Address,
    pub limit_total: i128,
    pub spent: i128,
    pub limit_per_tx: i128,
    pub allowed_merchants: Vec<Address>,
    pub status: PermissionStatus,
    pub expires_at_ledger: u32,
    pub created_at: u64,
}

#[contracttype]
#[derive(Clone, Debug)]
/// Emitted when a multi-owner permission is granted.
#[allow(missing_docs)]
pub struct MultiOwnerGrantedEvent {
    pub primary_owner: Address,
    pub delegate: Address,
    pub owner_count: u32,
    pub threshold: u32,
    pub total_limit: i128,
}

/// Emitted after a multi-owner delegated spend is successfully recorded (issue #326).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct MultiOwnerSpendEvent {
    pub primary_owner: Address,
    pub delegate: Address,
    pub merchant: Address,
    pub amount: i128,
    pub remaining: i128,
    pub signer_count: u32,
}

/// Proposal to reconfigure the quorum of a multi-owner permission without
/// tearing the grant down (issue #371).
///
/// Submitted to [`PermissionsContract::migrate_quorum_threshold`], which
/// authorizes it against the *existing* quorum before applying it.
///
/// # Why the record is addressed by `(primary_owner, delegate)`
///
/// The issue text sketched a `permission_id: u64` locator. No such
/// identifier exists for multi-owner grants — they are keyed by
/// `(owners[0], delegate)` — and minting one retroactively is impossible,
/// because already-deployed `MultiOwnerPermission` records carry no id to
/// backfill. Introducing an id today would also mean adding a field to that
/// `#[contracttype]`, which is *not* a backwards-compatible storage change:
/// previously written records would fail to decode and the permission would
/// read back as missing. That is precisely the data loss this issue exists to
/// prevent, so the proposal addresses the record the same way every other
/// multi-owner entry point does.
///
/// # Why `signers` rather than raw `signatures`
///
/// Owner identities are Soroban `Address`es and quorum has always been
/// enforced through `require_auth` auth frames (see
/// [`PermissionsContract::execute_spend_multi`]); no owner public key is ever
/// stored, so there is nothing to check an ed25519 `BytesN<64>` against.
/// Reusing the existing mechanism keeps one quorum definition across the
/// contract instead of two that can drift apart.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct UpdateQuorumThresholdProposal {
    /// `owners[0]` of the existing grant — the key the record is stored under.
    pub primary_owner: Address,
    /// The delegate whose spend authority is being governed.
    pub delegate: Address,
    /// Replacement quorum size; must satisfy `1 <= new_threshold <= new_owners.len()`.
    pub new_threshold: u32,
    /// Replacement owner set. `new_owners[0]` must remain `primary_owner`.
    pub new_owners: Vec<Address>,
    /// Owners endorsing this migration. At least the *current* threshold of
    /// distinct current owners must appear here.
    pub signers: Vec<Address>,
}

/// Pending signer-key rotation proposal for a multi-signature quorum.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct SignerRotationProposal {
    pub outgoing_signer: Address,
    pub incoming_signer: Address,
    pub effective_epoch: u32,
    pub approvals: Vec<Address>,
}

/// Emitted when a multi-owner permission's quorum is reconfigured in place
/// (issue #371). Only the quorum changed; the grant was never revoked, so
/// `limit_total`, `spent` and every nonce sequence carried over untouched.
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct QuorumThresholdMigratedEvent {
    pub primary_owner: Address,
    pub delegate: Address,
    pub old_threshold: u32,
    pub new_threshold: u32,
    pub old_owner_count: u32,
    pub new_owner_count: u32,
    /// Distinct current owners that authorized the migration.
    pub endorser_count: u32,
}

/// A spend queued by a delegate for asynchronous co-signing by the owners of a
/// multi-owner (quorum) grant (issue #377).
///
/// Enterprise co-signers are rarely online at the same time, so `propose_spend`
/// parks the spend for `SPEND_PROPOSAL_TTL_LEDGERS` (~24 hours) and each
/// co-signer adds one approval in a transaction of its own. The spend settles
/// automatically inside the approval that reaches the grant's `threshold`,
/// provided that happens before `expires_at_ledger`.
///
/// `approvals` only ever holds distinct registered owners, so a co-signer can
/// neither sign twice nor pad a transaction with repeats to reach quorum.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct PendingSpendProposal {
    pub proposal_id: u64,
    pub recipient: Address,
    pub amount: i128,
    pub approvals: Vec<Address>,
    pub expires_at_ledger: u32,
    pub is_executed: bool,
    /// Primary owner (`owners[0]`) of the grant this spend draws on.
    pub primary_owner: Address,
    /// The delegate that queued the spend.
    pub delegate: Address,
    /// Owner signatures required before the spend settles (the grant's
    /// `threshold`).
    pub threshold: u32,
    /// Ledger timestamp at which the spend was queued.
    pub proposed_at: u64,
}

/// Emitted when a delegate queues a spend for asynchronous co-signing
/// (issue #377).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct SpendProposedEvent {
    pub proposal_id: u64,
    pub delegate: Address,
    pub primary_owner: Address,
    pub recipient: Address,
    pub amount: i128,
    pub threshold: u32,
    pub expires_at_ledger: u32,
}

/// Emitted when an owner co-signs a queued spend, including the approval that
/// carries the proposal over the quorum and settles it (issue #377).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct SpendProposalApprovedEvent {
    pub proposal_id: u64,
    pub approver: Address,
    pub approval_count: u32,
    pub threshold: u32,
    pub executed: bool,
}

/// Emitted when a queued spend is withdrawn before it reaches quorum
/// (issue #377).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct SpendProposalCancelledEvent {
    pub proposal_id: u64,
    pub cancelled_by: Address,
}

/// Emitted when an admin registers a new approved metadata schema (issue #328).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct SchemaRegisteredEvent {
    pub admin: Address,
    pub schema: Symbol,
}

/// Emitted when an expired delegation's token allowance is reset to zero.
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct AllowanceReclaimedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub token: Address,
    /// Allowance that was outstanding before the reset.
    pub reclaimed_amount: i128,
}

/// Lightweight config for multi-merchant whitelisting and allowance tracking.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct PermissionConfig {
    pub merchants: Vec<Address>,
    pub allowance: i128,
}

#[contracttype]
#[derive(Clone, Debug)]
/// Emitted when a permission is granted.
#[allow(missing_docs)]
pub struct PermissionGrantedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub per_tx_limit: i128,
    pub total_limit: i128,
    /// Amount the previous record for `(owner, delegate)` had already spent
    /// before this (re-)grant. `0` for a first grant with no prior record.
    /// Lets consumers see that a re-grant reset spend accounting (issue #51).
    pub previous_spent: i128,
    /// Change in remaining allowance caused by this (re-)grant, i.e. the new
    /// total limit minus the previous remaining allowance. Positive when more
    /// spending power was added, negative when it was reduced (issue #51).
    pub remaining_delta: i128,
    pub expires_at_ledger: u32,
    pub merchant_count: u32,
}

#[contracttype]
#[derive(Clone, Debug)]
/// Emitted when a permission is revoked.
#[allow(missing_docs)]
pub struct PermissionRevokedEvent {
    pub owner: Address,
    pub delegate: Address,
}

#[contracttype]
#[derive(Clone, Debug)]
/// Emitted when a permission is transferred to a new delegate.
#[allow(missing_docs)]
pub struct PermissionTransferredEvent {
    pub owner: Address,
    pub old_delegate: Address,
    pub new_delegate: Address,
    pub remaining_allowance: i128,
}

/// Emitted after a delegated spend is successfully recorded (issue #99).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct PermissionSpendEvent {
    pub owner: Address,
    pub delegate: Address,
    pub merchant: Address,
    pub amount: i128,
    pub remaining: i128,
}

/// Canonical payload a delegate signs off-chain to authorize a gasless spend
/// submitted on their behalf by a relayer (issue #334). Serialized via
/// [`soroban_sdk::xdr::ToXdr`] to produce the exact bytes that are ed25519-signed
/// and later re-derived and verified inside `execute_spend_via_relayer`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct RelayedSpendMessage {
    pub owner: Address,
    pub delegate: Address,
    pub merchant: Address,
    pub amount: i128,
    pub nonce: u64,
    pub expiration_ledger: u32,
    pub epoch: u32,
}

/// Sponsorship details for [`PermissionsContract::execute_sponsored_relayed_spend`]
/// (issue #755): which sponsor pays the relayer's fee, how much the fee is,
/// and the delegate signature / nonce context authorizing the spend itself.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct SponsoredRelayedSpend {
    pub sponsor: Address,
    pub fee_stroops: i128,
    pub nonce: u64,
    pub expiration_ledger: u32,
    pub epoch: u32,
    pub signature: BytesN<64>,
}

/// Canonical payload a delegate signs off-chain to authorize a gasless spend
/// on a specific channel, submitted by a relayer (issue #367). Includes
/// `channel_id` to bind the signature to a specific nonce lane, preventing
/// cross-channel replay.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct ChannelRelayedSpendMessage {
    pub owner: Address,
    pub delegate: Address,
    pub merchant: Address,
    pub amount: i128,
    pub channel_id: u32,
    pub nonce: u64,
    pub expiration_ledger: u32,
    pub epoch: u32,
}

/// Signature bundle for a channel-based relayed spend (issue #367).
/// Carries the `channel_id` so the on-chain verifier can look up the correct
/// nonce lane, the `nonce` for replay protection within that lane, and the
/// ed25519 `signature` over the [`ChannelRelayedSpendMessage`].
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct ChannelSpendSignature {
    pub channel_id: u32,
    pub nonce: u64,
    pub signature: BytesN<64>,
}

/// Owner-controlled, seller-specific allowlist enforced on every spend for a
/// sensitive `(owner, delegate)` delegation (issue #296).
///
/// When `is_enabled` is true, spends (direct and relayed) are only permitted
/// to merchants in `merchants`; an enabled allowlist with no entries blocks
/// all spends (fail-closed). Bounded by `MAX_MERCHANTS_PER_PERMISSION`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct MerchantAllowlist {
    pub is_enabled: bool,
    pub merchants: Vec<Address>,
}

#[contracttype]
#[derive(Clone, Debug)]
/// Emitted when a delegation's seller allowlist is set or updated (issue #296).
#[allow(missing_docs)]
pub struct MerchantAllowlistUpdatedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub is_enabled: bool,
    pub merchant_count: u32,
}

#[contracttype]
#[derive(Clone, Debug)]
/// Emitted when an owner cancels stalled relayer nonces (issue #297).
#[allow(missing_docs)]
pub struct NonceCancelledEvent {
    pub owner: Address,
    pub delegate: Address,
    /// Highest nonce invalidated by this call.
    pub cancelled_nonce: u64,
    /// Next nonce a relayed spend must use after the cancellation.
    pub next_nonce: u64,
}

/// Emitted when an owner bulk-invalidates a range of relayer nonces for a
/// `(owner, delegate)` pair due to a suspected key compromise (issue #335).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct NonceBatchInvalidatedEvent {
    pub owner: Address,
    pub delegate: Address,
    /// Highest nonce that was invalidated by this call (`up_to_nonce`).
    pub up_to_nonce: u64,
    /// New expected nonce — the first nonce a relayed spend must use after
    /// the invalidation (`up_to_nonce + 1`).
    pub next_nonce: u64,
}

#[contracttype]
#[derive(Clone, Debug)]
/// Emitted when a permission's merchant whitelist changes.
#[allow(missing_docs)]
pub struct MerchantWhitelistChangedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub merchant_count: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
/// A pending allowance decrease waiting for its time-lock to expire.
#[allow(missing_docs)]
pub struct PendingAllowanceDecrement {
    pub amount: i128,
    pub execution_time: u64,
}

/// Typed allowance breakdown returned by `get_allowance_detail` (issue #98).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct RemainingAllowance {
    pub limit: i128,
    pub spent: i128,
    pub remaining: i128,
    pub expires_at_ledger: u32,
}

/// Contract identity returned by `version` (issue #103).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct ContractVersion {
    pub name: Symbol,
    pub semver: Symbol,
}

/// Stored when a permission is paused; cleared on resume (issue #105).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct PauseMetadata {
    pub paused_by: Address,
    pub reason_code: Symbol,
    pub paused_at_ledger: u32,
}

#[contracttype]
#[derive(Clone, Debug)]
/// Emitted when a permission is paused.
#[allow(missing_docs)]
pub struct PermissionPausedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub paused_by: Address,
    pub reason_code: Symbol,
}

#[contracttype]
#[derive(Clone, Debug)]
pub struct PermissionResumedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub resumed_by: Address,
}

/// Global pause state for new permission grants (issue #186).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PermissionPauseState {
    pub grants_paused: bool,
    pub updated_at_ledger: u32,
}

/// Emitted when the global grant pause state changes (issue #186).
#[contracttype]
#[derive(Clone, Debug)]
pub struct GrantPauseChangedEvent {
    pub grants_paused: bool,
    pub changed_by: Address,
    pub ledger: u32,
}

/// Emitted when an allowance decrease is queued for execution after the
/// timelock, so indexers can observe the request before it is applied.
#[contracttype]
#[derive(Clone, Debug)]
pub struct AllowanceDecreaseQueuedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub amount: i128,
    pub execution_time: u64,
}

/// Emitted when an allowance decrease is successfully applied (issue #189).
#[contracttype]
#[derive(Clone, Debug)]
pub struct AllowanceDecreasedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub old_limit: i128,
    pub new_limit: i128,
}

/// Emitted when an allowance increase is successfully applied.
#[contracttype]
#[derive(Clone, Debug)]
pub struct AllowanceIncreasedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub old_limit: i128,
    pub new_limit: i128,
}

/// Emitted when the admin configures a new spend velocity limit (#324).
#[contracttype]
#[derive(Clone, Debug)]
pub struct VelocityLimitSetEvent {
    pub previous: Option<u32>,
    pub current: u32,
    pub set_by: Address,
}

/// Emitted when the admin configures the wall-clock velocity floor (#290).
#[contracttype]
#[derive(Clone, Debug)]
pub struct VelocityLimitSecsSetEvent {
    pub previous: Option<u64>,
    pub current: u64,
    pub set_by: Address,
}

/// Velocity state for a single (owner, delegate) pair, returned by
/// `get_velocity_state` (issue #290).
///
/// `min_interval_ledgers` / `last_spend_ledger` drive the authoritative,
/// drift-free check against `env.ledger().sequence()`. The timestamp fields
/// are an optional secondary floor that can only make the limiter stricter.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VelocityLimit {
    pub min_interval_ledgers: u32,
    pub last_spend_ledger: u32,
    pub min_interval_secs: u64,
    pub last_spend_timestamp: u64,
}

/// Business-hour / day-of-week spend restriction for a single (owner,
/// delegate) delegation (issue #315).
///
/// `start_hour_utc`/`end_hour_utc` are hours-of-day in `[0, 24)`. A spend's
/// hour (derived from `env.ledger().timestamp()`) must fall in
/// `[start_hour_utc, end_hour_utc)` when `start_hour_utc < end_hour_utc`, or
/// in `[start_hour_utc, 24) ∪ [0, end_hour_utc)` when `start_hour_utc >
/// end_hour_utc` (an overnight window, e.g. 22 -> 6). Equal start/end hours
/// disable the hour-of-day check (any hour is allowed) so the restriction
/// can be day-of-week-only.
///
/// `allowed_days_bitmap` is a 7-bit mask, bit 0 = Monday through bit 6 =
/// Sunday (bits 7-31 must be zero). A day whose bit is unset is fully
/// blocked regardless of hour.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct TimeWindowRestriction {
    pub start_hour_utc: u32,
    pub end_hour_utc: u32,
    pub allowed_days_bitmap: u32,
}

/// Emitted when a delegation's business-hour restriction is set or cleared
/// (issue #315).
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct TimeWindowRestrictionSetEvent {
    pub owner: Address,
    pub delegate: Address,
    pub start_hour_utc: u32,
    pub end_hour_utc: u32,
    pub allowed_days_bitmap: u32,
}

/// Rolling-window spend cap for a single (owner, delegate) pair (issue #368).
///
/// Complements the per-transaction limit: even a delegate that stays under
/// `limit_per_tx` on every call cannot move more than `max_spend_in_window`
/// within any `window_ledgers`-long sliding window.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RollingWindowLimit {
    /// Length of the sliding window, in ledgers.
    pub window_ledgers: u32,
    /// Maximum cumulative spend allowed within one window.
    pub max_spend_in_window: i128,
    /// Cumulative spend recorded so far in the current window.
    pub current_window_spend: i128,
    /// Ledger at which the current window started.
    pub window_start_ledger: u32,
}

/// Emitted when the admin configures the rolling-window velocity cap (#368).
#[contracttype]
#[derive(Clone, Debug)]
pub struct RollingWindowSetEvent {
    pub previous_window_ledgers: u32,
    pub previous_max_spend: i128,
    pub window_ledgers: u32,
    pub max_spend_in_window: i128,
    pub set_by: Address,
}

/// Emitted when the expiry of a permission is updated via `update_expiry` (issue #102).
#[contracttype]
#[derive(Clone, Debug)]
pub struct PermissionExpiryUpdatedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub old_expiry: u32,
    pub new_expiry: u32,
}

/// Emitted by `set_relayer_key` whenever a delegate's relayer signing key
/// is registered or rotated, so a key swap (e.g. from a compromised
/// delegate) leaves an on-chain trace.
#[contracttype]
#[derive(Clone, Debug)]
pub struct RelayerKeyChangedEvent {
    pub delegate: Address,
    pub old_key: Option<BytesN<32>>,
    pub new_key: BytesN<32>,
}

/// Emitted by `renew_permission` when a renewal's requested extension would
/// overflow `u32` and is instead capped at `u32::MAX`, so callers get an
/// explicit signal rather than a silently saturated expiry.
#[contracttype]
#[derive(Clone, Debug)]
pub struct PermissionExpiryCappedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub capped_at: u32,
}

/// Emitted when an expired permission record is pruned from persistent storage (issue #374).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct PermissionPrunedEvent {
    pub owner: Address,
    pub delegate: Address,
    pub keeper: Address,
    pub pruned_at_ledger: u32,
}

/// Emitted by `propose_admin` when the current admin proposes a successor
/// as part of the two-step admin transfer.
#[contracttype]
#[derive(Clone, Debug)]
pub struct AdminProposedEvent {
    pub current_admin: Address,
    pub new_admin: Address,
}

/// Emitted by `accept_admin` once the proposed successor accepts the role.
#[contracttype]
#[derive(Clone, Debug)]
pub struct AdminAcceptedEvent {
    pub previous_admin: Address,
    pub new_admin: Address,
}

/// Emitted when an admin freezes a relayer address, immediately blocking all
/// delegated spend entry points submitted by that relayer.
#[contracttype]
#[derive(Clone, Debug)]
pub struct RelayerFrozenEvent {
    pub admin: Address,
    pub relayer: Address,
}

/// A single entry in the on-chain audit log for a (owner, delegate) pair.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditLogEntry {
    pub action: Symbol,
    pub actor: Address,
    pub timestamp: u64,
}

/// One bounded page from a permission's retained audit trail.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditTrailPage {
    pub entries: Vec<AuditLogEntry>,
    pub total_entries: u32,
    pub next_cursor: Option<u32>,
}

/// Compact read-only status view for a single delegation (issue #100).
///
/// `active`    – true only when the delegate can currently spend.
/// `reason`    – short code describing the state:
///               `"active"`, `"revoked"`, `"expired"`, `"exhausted"`, `"paused"`,
///               `"not_found"`.
/// `remaining` – remaining allowance (0 when not active).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DelegateStatusView {
    pub active: bool,
    pub reason: Symbol,
    pub remaining: i128,
}

/// Status view that surfaces `PermissionStatus` explicitly rather than only
/// a derived `active`/`reason` pair, so callers can distinguish e.g.
/// "revoked" from "no budget left" without relying on `reason` string
/// matching.
///
/// `remaining` is `0` for every non-`Active` state (matching
/// `DelegateStatusView`'s existing convention) — it does not reflect the
/// permission's underlying allowance once it is no longer spendable.
/// `expires_at_ledger` is always the record's stored expiry regardless of
/// status, or `0` when no permission record exists for this pair.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DelegateStatusV2 {
    pub owner: Address,
    pub delegate: Address,
    pub status: PermissionStatus,
    pub remaining: i128,
    pub expires_at_ledger: u32,
}

///
/// `allowed`       – true when all validation rules would pass.
/// `reason`        – short code describing the outcome:
///                   `"ok"`, `"not_found"`, `"expired"`, `"paused"`,
///                   `"unauthorized"`, `"per_tx_limit"`, `"total_limit"`,
///                   `"bad_merchant"`.
/// `remaining_after` – allowance that would be left if the spend were
///                   executed (equals current remaining when `allowed`
///                   is false).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpendPreview {
    pub allowed: bool,
    pub reason: Symbol,
    pub remaining_after: i128,
}

/// Compact receipt returned after a successful grant (issue #180).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PermissionReceipt {
    pub owner: Address,
    pub delegate: Address,
    pub limit: i128,
    pub expires_at_ledger: u32,
    pub active: bool,
}

/// Optional metadata linking on-chain policy to off-chain descriptions (issue #181).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PermissionMetadata {
    pub policy_hash: BytesN<32>,
    pub schema: Symbol,
}

/// On-chain spend analytics for a single (owner, delegate) delegation,
/// updated on every successful spend (issue #336).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PermissionUsageStats {
    pub total_spends: u64,
    pub total_spent: i128,
    pub average_spend: i128,
    pub largest_spend: i128,
    pub first_spend_ledger: u32,
    pub last_spend_ledger: u32,
}

/// Non-truncating usage telemetry view (issue: add spend-count and
/// BPS-denominated average to usage stats).
///
/// `average_spent_bps` is `total_spent * 10_000 / spend_count`, i.e. the
/// average spend amount expressed in basis points of a single unit, which
/// preserves precision that plain integer-division of `average_spend`
/// would otherwise round away for small or skewed spend counts. Both this
/// and `average_spend` use truncating integer division; callers needing
/// the exact fractional remainder should derive it from `total_spent` and
/// `spend_count` directly.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsageStatsView {
    pub spend_count: u64,
    pub total_spent: i128,
    pub average_spent_bps: u64,
    pub last_spend_ledger: Option<u32>,
}

/// Tracks the total spent amount and most recent spend ledger for audit and freshness checks.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PermissionUsage {
    pub spent: i128,
    pub last_spend_ledger: Option<u32>,
}

/// On-chain verification policy describing how many attestations a merchant
/// must hold to be considered verified.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct VerificationPolicy {
    pub required: u32,
}

/// Per-merchant verification state. `verified_at` records the timestamp at
/// which the merchant last satisfied the policy in force at that time, so a
/// later policy increase can grant a fair grace period rather than instantly
/// invalidating pre-existing merchants.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct MerchantVerification {
    pub verifications: u32,
    pub verified_at: u64,
    pub required_at_verification: u32,
}

/// Emitted when a merchant's verification status is re-evaluated against the
/// currently active policy.
#[contracttype]
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct MerchantRevalidatedEvent {
    pub merchant_id: u64,
    pub verifications: u32,
    pub required: u32,
    pub compliant: bool,
    pub grace_deadline: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpendExecutionResult {
    pub remaining_allowance: i128,
    pub new_spend_ledger: u32,
}

/// Read-only view of the merchant restriction configured under a delegation
/// permission. `None` when the delegation pair has no permission record or
/// the whitelist is empty.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MerchantRestriction {
    pub owner: Address,
    pub delegate: Address,
    pub merchant: Option<Address>,
}

/// Full merchant whitelist for a delegation pair, bounded by
/// `MAX_MERCHANTS_PER_PERMISSION`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MerchantRestrictionView {
    pub merchants: Vec<Address>,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChildPermission {
    pub delegate: Address,
    pub limit_total: i128,
    pub limit_per_tx: i128,
    pub created_at: u64,
}

#[contracttype]
pub enum DataKey {
    /// Immutable recurring quota and lifetime spend for a permission pair.
    RecurringQuota(Address, Address),
    Permission(Address, Address),
    /// Temporary session-key authorization and spend state for an owner/key pair.
    EphemeralSession(Address, Address),
    PendingDecrement(Address, Address),
    PauseMetadata(Address, Address),
    Admin,
    PendingAdmin,
    GrantPauseState,
    Metadata(Address, Address),
    /// Instance-level flag: when true, grant() allows owner == delegate.
    AllowSelfDelegation,
    /// Delegate's registered ed25519 public key used to verify relayed spends.
    RelayerKey(Address),
    /// Next expected nonce for a (owner, delegate) pair's relayed spends.
    RelayerNonce(Address, Address),
    /// Execution epoch for a (owner, delegate) pair's relayed spends.
    ExecutionEpoch(Address, Address),
    /// On-chain usage analytics for a (owner, delegate) pair.
    UsageStats(Address, Address),
    /// Multi-owner permission, keyed by (owners[0], delegate).
    MultiPermission(Address, Address),
    /// Index of primary owners that co-signed a multi-owner grant for a given
    /// delegate, keyed by that delegate (issue #377).
    DelegateMultiGrants(Address),
    /// Monotonic id source for queued spend proposals (issue #377).
    SpendProposalCounter,
    /// A queued spend awaiting asynchronous co-signing (issue #377).
    SpendProposal(u64),
    /// Queued spend proposal ids for one delegate, oldest first (issue #377).
    DelegateSpendProposals(Address),
    /// Instance-level list of approved `PermissionMetadata.schema` identifiers.
    SchemaRegistry,
    /// List of child delegates granted under a (owner, delegate) pair via `grant_child`.
    Children(Address, Address),
    /// Instance-level inactivity threshold in seconds used by `sweep_inactive`.
    InactivityThreshold,
    /// Instance-level minimum number of ledgers between successive spends (velocity limit).
    MinSpendInterval,
    /// Instance-level delay in seconds before a scheduled allowance decrease can execute.
    DecreaseTimelockSecs,
    /// Last ledger on which a spend was executed for a (owner, delegate) pair.
    LastSpendLedger(Address, Address),
    /// Instance-level minimum number of seconds between successive spends,
    /// checked in addition to `MinSpendInterval` (issue #290).
    MinSpendIntervalSecs,
    /// Ledger timestamp of the last spend for a (owner, delegate) pair.
    LastSpendTimestamp(Address, Address),
    /// Instance-level rolling-window velocity configuration (issue #368).
    RollingWindowConfig,
    /// Per-pair rolling-window spend state (issue #368).
    RollingWindowState(Address, Address),
    /// Legacy serialized audit log retained for lazy migration.
    AuditLog(Address, Address),
    /// Physical ring-buffer index of a retained audit entry.
    AuditLogAt(Address, Address, u32),
    /// Oldest physical ring-buffer slot for a pair's audit log.
    AuditLogStart(Address, Address),
    /// Number of entries retained for a pair, capped at `MAX_AUDIT_ENTRIES`.
    AuditLogCount(Address, Address),
    /// Index of delegate addresses granted by a given owner.
    UserPermissions(Address),
    /// Seller-specific allowlist for a sensitive (owner, delegate) delegation.
    MerchantAllowlist(Address, Address),
    /// Business-hour / day-of-week spend restriction for a (owner, delegate)
    /// delegation (issue #315).
    TimeWindowRestriction(Address, Address),
    /// Function scope restricting a (owner, delegate) delegation to specific
    /// contract entrypoints (issue #369). Absent means unscoped.
    PermissionScope(Address, Address),
    /// Index of owner addresses that have granted permissions to a given delegate.
    DelegatePermissions(Address),
    /// Delegation-hierarchy metadata for a (owner, delegate) permission.
    Hierarchy(Address, Address),
    /// Next expected nonce for a (owner, delegate, channel_id) triple's relayed spends.
    /// Enables parallel multi-channel nonce lanes (issue #367).
    ChannelNonce(Address, Address, u32),
    /// Channel IDs (`u32`) with a recorded `ChannelNonce` for `(owner, delegate)`
    /// so pruning removes only used lanes instead of scanning `0..=255` (issue #934).
    ActiveChannels(Address, Address),
    /// Instance-level active verification policy.
    VerificationPolicy,
    /// Per-merchant verification state, keyed by merchant id.
    MerchantVerification(u64),
    /// Instance-level grace period (seconds) granted to pre-existing
    /// merchants when the required verification count increases.
    VerificationGracePeriodSecs,
    /// Admin-frozen relayer flag. When present and `true`, all delegated
    /// spend entry points submitted by this relayer are blocked.
    FrozenRelayer(Address),
}

/// Computes `current + ttl` as an absolute expiry ledger.
///
/// Unchecked `u32` addition would wrap for large TTLs (e.g. `u32::MAX`),
/// producing an expiry in the past and an instantly-expired grant. Overflow
/// is instead reported as [`PermissionError::InvalidExpiry`] (2412).
pub fn compute_expiry_ledger(current: u32, ttl: u32) -> Result<u32, PermissionError> {
    current
        .checked_add(ttl)
        .ok_or(PermissionError::InvalidExpiry)
}

#[contract]
pub struct PermissionsContract;

// The `#[contractimpl]` macro generates client/wrapper functions that mirror
// the ABI entry-point signatures above; they cannot be annotated individually
// from user code, so the allow lives on the impl block for those generated
// wrappers only. User-defined functions carry their own scoped allows.
/// Extends the TTL on a persistent storage key when it falls below [`PERMISSION_TTL_THRESHOLD`].
#[allow(clippy::too_many_arguments)]
pub fn bump_persistent_ttl(env: &Env, key: &DataKey) {
    env.storage()
        .persistent()
        .extend_ttl(key, PERMISSION_TTL_THRESHOLD, PERMISSION_TTL_BUMP);
}

/// Extends the TTL on instance storage keys when they fall below
/// [`INSTANCE_TTL_THRESHOLD`]. This prevents critical instance keys from being
/// evicted during archival.
pub fn bump_instance_ttl(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_BUMP);
}

/// Extends the TTL on a persistent storage key if it falls below the threshold.
/// This prevents active permissions from being evicted during archival.
pub(crate) fn extend_persistent_ttl_if_needed(env: &Env, key: &DataKey) {
    bump_persistent_ttl(env, key);
}

#[contractimpl]
impl PermissionsContract {
    /// Records a (owner, delegate) delegation as a **first grant**.
    ///
    /// A plain `grant` refuses to silently overwrite a live permission
    /// (issue #51): if an Active/Paused record already exists for this
    /// `(owner, delegate)` pair, it returns [`PermissionError::AlreadyGranted`]
    /// instead of resetting its spend accounting. Callers that deliberately
    /// want to replace an existing delegation must use [`Self::re_grant`].
    ///
    /// A `ttl_ledgers` of `0` is rejected with [`PermissionError::InvalidTtl`]:
    /// it would record a permission that is already expired (issue #10).
    pub fn grant(
        env: Env,
        owner: Address,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
    ) -> Result<(), PermissionError> {
        if ttl_ledgers == 0 {
            return Err(PermissionError::InvalidTtl);
        }

        Self::grant_impl(
            env,
            owner,
            delegate,
            limit_total,
            limit_per_tx,
            allowed_merchants,
            ttl_ledgers,
            false,
            None,
        )
    }

    /// Grants a session key a temporary, aggregate spend allowance.
    ///
    /// The record is stored only in temporary storage and expires after the
    /// configured inclusive ledger boundary. Lifetimes are capped at
    /// [`MAX_SESSION_WINDOW_LEDGERS`].
    pub fn grant_ephemeral_session(
        env: Env,
        owner: Address,
        config: SessionKeyConfig,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        if recurring_quota::load(&env, &owner, &config.session_key).is_some() {
            return Err(PermissionError::AlreadyGranted);
        }
        if owner == config.session_key || config.max_spend_per_session <= 0 {
            return Err(PermissionError::InvalidParam);
        }
        if config.granted_scopes == 0
            || config.granted_scopes & !OperationScope::AllOperations.bit() != 0
        {
            return Err(PermissionError::InvalidParam);
        }

        let current_ledger = env.ledger().sequence();
        if config.valid_until_ledger < current_ledger {
            return Err(PermissionError::Expired);
        }
        let duration = config.valid_until_ledger - current_ledger;
        if duration > MAX_SESSION_WINDOW_LEDGERS {
            return Err(PermissionError::InvalidParam);
        }

        // Issue #566: expires_at must be a future timestamp so the session
        // has a valid absolute wall-clock deadline from the moment it is granted.
        if config.expires_at <= env.ledger().timestamp() {
            return Err(PermissionError::SessionExpired);
        }

        if let Some(state) = env
            .storage()
            .instance()
            .get::<DataKey, PermissionPauseState>(&DataKey::GrantPauseState)
        {
            if state.grants_paused {
                return Err(PermissionError::GrantsPaused);
            }
        }

        let key = DataKey::EphemeralSession(owner.clone(), config.session_key.clone());
        if env.storage().persistent().has(&DataKey::Permission(
            owner.clone(),
            config.session_key.clone(),
        )) || env.storage().temporary().has(&key)
        {
            return Err(PermissionError::AlreadyGranted);
        }

        let ttl_ledgers = duration
            .checked_add(1)
            .ok_or(PermissionError::InvalidExpiry)?;
        current_ledger
            .checked_add(ttl_ledgers)
            .ok_or(PermissionError::InvalidExpiry)?;

        env.storage()
            .temporary()
            .set(&key, &EphemeralSessionState { config, spent: 0 });
        env.storage()
            .temporary()
            .extend_ttl(&key, ttl_ledgers, ttl_ledgers);

        Ok(())
    }

    /// Returns the number of attestations currently recorded for `merchant_id`.
    fn get_merchant_verifications_count(env: &Env, merchant_id: u64) -> u32 {
        env.storage()
            .persistent()
            .get::<DataKey, MerchantVerification>(&DataKey::MerchantVerification(merchant_id))
            .map(|v| v.verifications)
            .unwrap_or(0)
    }

    /// Returns the currently active verification policy, defaulting to a
    /// zero-attestation policy when none has been configured.
    fn get_active_verification_policy(env: &Env) -> VerificationPolicy {
        env.storage()
            .instance()
            .get(&DataKey::VerificationPolicy)
            .unwrap_or(VerificationPolicy { required: 0 })
    }

    /// Returns the configured grace period (seconds) for pre-existing
    /// merchants when the required verification count increases.
    fn get_verif_grace_secs(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::VerificationGracePeriodSecs)
            .unwrap_or(DEFAULT_VERIFICATION_GRACE_PERIOD_SECS)
    }

    /// Dynamically evaluates whether `merchant_id` satisfies `policy`.
    ///
    /// Unlike a static boolean flag, this reads the merchant's current
    /// attestation count on every call, so a policy increase immediately
    /// affects the result for merchants verified under an older policy.
    pub fn recheck_merchant_verification(
        env: &Env,
        merchant_id: u64,
        policy: VerificationPolicy,
    ) -> bool {
        let current_verifications = Self::get_merchant_verifications_count(env, merchant_id);
        current_verifications >= policy.required
    }

    /// Sets the active verification policy. Admin-only.
    ///
    /// When the required attestation count increases, merchants already
    /// verified under the previous policy are not immediately invalidated;
    /// instead they receive a grace period (see
    /// `set_verif_grace_secs`) during which they may acquire
    /// the additional attestations.
    pub fn set_verification_policy(
        env: Env,
        admin: Address,
        required: u32,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;
        env.storage().instance().set(
            &DataKey::VerificationPolicy,
            &VerificationPolicy { required },
        );
        bump_instance_ttl(&env);
        Ok(())
    }

    /// Returns the currently active verification policy.
    pub fn get_verification_policy(env: Env) -> VerificationPolicy {
        Self::get_active_verification_policy(&env)
    }

    /// Configures the grace period (seconds) granted to pre-existing
    /// merchants when the required verification count increases. Admin-only.
    /// Values are bounded to `MAX_VERIFICATION_GRACE_PERIOD_SECS`.
    pub fn set_verif_grace_secs(
        env: Env,
        admin: Address,
        secs: u64,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;
        if secs > MAX_VERIFICATION_GRACE_PERIOD_SECS {
            return Err(PermissionError::InvalidParam);
        }
        env.storage()
            .instance()
            .set(&DataKey::VerificationGracePeriodSecs, &secs);
        bump_instance_ttl(&env);
        Ok(())
    }

    /// Records (or updates) the attestation count for a merchant. Admin-only.
    ///
    /// When the merchant meets the currently active policy, `verified_at` is
    /// stamped with the current ledger timestamp so a later policy increase
    /// can compute a fair grace deadline from the moment of verification.
    pub fn set_merchant_verifications(
        env: Env,
        admin: Address,
        merchant_id: u64,
        verifications: u32,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;

        let policy = Self::get_active_verification_policy(&env);
        let now = env.ledger().timestamp();
        let existing: Option<MerchantVerification> = env
            .storage()
            .persistent()
            .get(&DataKey::MerchantVerification(merchant_id));

        let verified_at = if verifications >= policy.required {
            now
        } else {
            existing.map(|v| v.verified_at).unwrap_or(0)
        };

        env.storage().persistent().set(
            &DataKey::MerchantVerification(merchant_id),
            &MerchantVerification {
                verifications,
                verified_at,
                required_at_verification: policy.required,
            },
        );

        Ok(())
    }

    /// Returns the stored verification state for a merchant, if any.
    pub fn get_merchant_verification(env: Env, merchant_id: u64) -> Option<MerchantVerification> {
        env.storage()
            .persistent()
            .get(&DataKey::MerchantVerification(merchant_id))
    }

    /// Re-evaluates a merchant's verification status against the currently
    /// active policy and returns whether the merchant is compliant.
    ///
    /// Merchants that were verified under an older, lower-threshold policy
    /// are not immediately invalidated when the required count increases.
    /// Instead, they are granted a grace period (measured from the moment
    /// they were last verified) during which they may acquire the additional
    /// attestations. Once the grace period elapses without the merchant
    /// meeting the new threshold, this returns `false` and the merchant is
    /// considered non-compliant.
    ///
    /// # Errors
    /// - [`PermissionError::VerificationGracePeriod`] when the merchant is
    ///   below the required threshold but still within the grace period.
    /// - [`PermissionError::VerificationBelowPolicy`] when the merchant is
    ///   below the required threshold and the grace period has elapsed.
    pub fn revalidate_merchant_status(env: Env, merchant_id: u64) -> Result<bool, PermissionError> {
        let policy = Self::get_active_verification_policy(&env);
        let verifications = Self::get_merchant_verifications_count(&env, merchant_id);

        if verifications >= policy.required {
            return Ok(true);
        }

        // Below the current policy threshold. Determine whether the merchant
        // is still within the grace period granted for pre-existing
        // verifications.
        let grace_secs = Self::get_verif_grace_secs(&env);
        let now = env.ledger().timestamp();

        let verified_at = env
            .storage()
            .persistent()
            .get::<DataKey, MerchantVerification>(&DataKey::MerchantVerification(merchant_id))
            .map(|v| v.verified_at)
            .unwrap_or(0);

        let grace_deadline = verified_at.saturating_add(grace_secs);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("mrevalid")),
            MerchantRevalidatedEvent {
                merchant_id,
                verifications,
                required: policy.required,
                compliant: false,
                grace_deadline,
            },
        );

        if verified_at > 0 && now < grace_deadline {
            Err(PermissionError::VerificationGracePeriod)
        } else {
            Err(PermissionError::VerificationBelowPolicy)
        }
    }

    /// Grant a spending permission bounded to the calendar ledger window
    /// `[not_before_ledger, not_after_ledger]`.
    pub fn grant_bounded(
        env: Env,
        owner: Address,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        not_before_ledger: u32,
        not_after_ledger: u32,
    ) -> Result<(), PermissionError> {
        if not_after_ledger == 0 || not_before_ledger > not_after_ledger {
            return Err(PermissionError::InvalidParam);
        }
        let current_ledger = env.ledger().sequence();
        if not_after_ledger <= current_ledger {
            return Err(PermissionError::InvalidTtl);
        }
        let ttl_ledgers = not_after_ledger - current_ledger;
        Self::grant_impl(
            env.clone(),
            owner.clone(),
            delegate.clone(),
            limit_total,
            limit_per_tx,
            allowed_merchants,
            ttl_ledgers,
            false,
            None,
        )?;
        let key = DataKey::Permission(owner, delegate);
        let mut record: PermissionRecord = env.storage().persistent().get(&key).unwrap();
        record.not_before_ledger = not_before_ledger;
        record.not_after_ledger = not_after_ledger;
        record.expires_at_ledger = not_after_ledger;
        env.storage().persistent().set(&key, &record);
        extend_persistent_ttl_if_needed(&env, &key);
        Ok(())
    }

    /// Explicitly replaces an existing delegation's terms (issue #51).
    ///
    /// Unlike [`Self::grant`], this is permitted on a live (Active/Paused)
    /// permission. The emitted [`PermissionGrantedEvent`] carries the previous
    /// record's `spent` (as `previous_spent`) and the resulting change in
    /// remaining allowance (as `remaining_delta`), so spend accounting is
    /// never erased without a distinguishable signal.
    ///
    /// Fails with [`PermissionError::PermissionNotFound`] if no permission
    /// exists yet for `(owner, delegate)` — use `grant` for a first grant.
    pub fn re_grant(
        env: Env,
        owner: Address,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
    ) -> Result<(), PermissionError> {
        Self::grant_impl(
            env,
            owner,
            delegate,
            limit_total,
            limit_per_tx,
            allowed_merchants,
            ttl_ledgers,
            true,
            None,
        )
    }

    /// Records a first grant whose authority is restricted to `scope`
    /// (issue #369).
    ///
    /// Behaves exactly like [`Self::grant`] except that the resulting record
    /// carries a [`ScopedPermissionConfig`]: the delegate can only ever
    /// execute the listed entrypoints on `scope.target_contract`, and must
    /// route every spend through [`Self::execute_spend_scoped`] so the
    /// invocation is actually checked.
    ///
    /// Fails with [`PermissionError::InvalidParam`] if `scope` is malformed
    /// (empty or duplicate function symbols, or more than
    /// `MAX_FUNCTIONS_PER_PERMISSION` of them).
    // Reason: Soroban ABI entry point — signature is part of the published
    // on-chain ABI and cannot be restructured without a breaking change.
    #[allow(clippy::too_many_arguments)]
    pub fn grant_scoped(
        env: Env,
        owner: Address,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
        scope: ScopedPermissionConfig,
    ) -> Result<(), PermissionError> {
        Self::grant_impl(
            env,
            owner,
            delegate,
            limit_total,
            limit_per_tx,
            allowed_merchants,
            ttl_ledgers,
            false,
            Some(scope),
        )
    }

    /// Explicitly replaces an existing delegation's terms with a new
    /// [`ScopedPermissionConfig`] (issue #369).
    ///
    /// The mirror of [`Self::grant_scoped`] for a live permission: same
    /// `AlreadyGranted` / `PermissionNotFound` semantics as
    /// [`Self::re_grant`], and the scope is replaced wholesale rather than
    /// merged, so an owner can narrow (or drop, via [`Self::re_grant`]) a
    /// delegate's authority in one call.
    // Reason: Soroban ABI entry point — signature is part of the published
    // on-chain ABI and cannot be restructured without a breaking change.
    #[allow(clippy::too_many_arguments)]
    pub fn re_grant_scoped(
        env: Env,
        owner: Address,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
        scope: ScopedPermissionConfig,
    ) -> Result<(), PermissionError> {
        Self::grant_impl(
            env,
            owner,
            delegate,
            limit_total,
            limit_per_tx,
            allowed_merchants,
            ttl_ledgers,
            true,
            Some(scope),
        )
    }

    /// Shared implementation for `grant` / `re_grant` and their scoped variants.
    ///
    /// `re_grant` opts the caller into replacing an existing live permission
    /// and reports the previous spent / remaining delta on the event so spend
    /// accounting is never silently discarded. `scope` is stored verbatim on
    /// the new record; a `None` scope therefore clears any scope a previous
    /// grant carried, mirroring how `store_metadata` drops stale metadata.
    #[allow(clippy::too_many_arguments)]
    fn grant_impl(
        env: Env,
        owner: Address,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
        re_grant: bool,
        scope: Option<ScopedPermissionConfig>,
    ) -> Result<(), PermissionError> {
        if ttl_ledgers == 0 {
            return Err(PermissionError::InvalidTtl);
        }

        owner.require_auth();

        if env
            .storage()
            .temporary()
            .has(&DataKey::EphemeralSession(owner.clone(), delegate.clone()))
        {
            return Err(PermissionError::AlreadyGranted);
        }

        // Issue #186: block new grants when globally paused
        if let Some(state) = env
            .storage()
            .instance()
            .get::<DataKey, PermissionPauseState>(&DataKey::GrantPauseState)
        {
            if state.grants_paused {
                return Err(PermissionError::GrantsPaused);
            }
        }

        // Reject self-delegation unless the contract config explicitly allows it (issue #182).
        let allow_self: bool = env
            .storage()
            .instance()
            .get(&DataKey::AllowSelfDelegation)
            .unwrap_or(false);
        if !allow_self && owner == delegate {
            return Err(PermissionError::SelfDelegationNotAllowed);
        }

        // Reject nonsensical limits: per-tx must be positive and the total
        // allowance must be at least one full per-tx spend.
        if limit_per_tx <= 0 || limit_total < limit_per_tx {
            return Err(PermissionError::InvalidParam);
        }

        // Validate merchant whitelist bounds and uniqueness.
        Self::validate_merchant_list(&env, &allowed_merchants)?;

        // Issue #369: reject a malformed function scope before any state is
        // touched, so a grant never lands with an unenforceable scope.
        if let Some(ref scope) = scope {
            Self::validate_scope_config(&env, scope)?;
        }

        // Issue #51: distinguish a first grant from a re-grant. A plain grant
        // must not silently overwrite a live delegation and reset its spend
        // accounting; only an explicit re-grant replaces it, and it reports
        // the previous spent amount and the remaining-allowance delta.
        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let existing: Option<PermissionRecord> = env.storage().persistent().get(&key);
        let (previous_spent, old_remaining) = match &existing {
            Some(r) => (r.spent, r.limit_total - r.spent),
            None => (0, 0),
        };
        match &existing {
            Some(r)
                if !re_grant
                    && matches!(
                        r.status,
                        PermissionStatus::Active | PermissionStatus::Paused
                    ) =>
            {
                return Err(PermissionError::AlreadyGranted);
            }
            None if re_grant => {
                return Err(PermissionError::PermissionNotFound);
            }
            _ => {}
        }

        let expires_at_ledger = Self::grant_expiry_ledger(&env, ttl_ledgers)?;

        let user_perms_key = DataKey::UserPermissions(owner.clone());
        let mut delegates: Vec<Address> = env
            .storage()
            .persistent()
            .get(&user_perms_key)
            .unwrap_or(Vec::new(&env));
        if !delegates.contains(&delegate) {
            delegates.push_back(delegate.clone());
            env.storage().persistent().set(&user_perms_key, &delegates);
            extend_persistent_ttl_if_needed(&env, &user_perms_key);
        }

        let record = PermissionRecord {
            owner: owner.clone(),
            delegate: delegate.clone(),
            limit_total,
            spent: 0,
            limit_per_tx,
            allowed_merchants: allowed_merchants.clone(),
            status: PermissionStatus::Active,
            expires_at_ledger,
            created_at: env.ledger().timestamp(),
            not_before_ledger: 0,
            not_after_ledger: 0,
            epoch: Epoch::Daily,
            last_reset_ledger: env.ledger().sequence(),
            parent_owner: None,
            parent_delegate: None,
        };

        env.storage().persistent().set(&key, &record);
        extend_persistent_ttl_if_needed(&env, &key);

        let epoch_key = DataKey::ExecutionEpoch(owner.clone(), delegate.clone());
        let epoch_config = env
            .storage()
            .persistent()
            .get(&epoch_key)
            .unwrap_or(EpochConfig {
                current_epoch: 0,
                epoch_started_ledger: env.ledger().sequence(),
            });
        env.storage().persistent().set(&epoch_key, &epoch_config);
        extend_persistent_ttl_if_needed(&env, &epoch_key);

        // Issue #369: a `None` scope clears any scope a previous grant
        // carried, so `re_grant` can never leave a stale, unenforced scope
        // behind. `re_grant_with_metadata` passes the live scope back in, so
        // comparing against the previous value keeps the scope event to
        // genuine changes instead of re-announcing an unchanged scope.
        let previous_scope: Option<ScopedPermissionConfig> =
            Self::load_scope(&env, &owner, &delegate);
        let scope_changed = previous_scope != scope;
        Self::store_scope(&env, &owner, &delegate, scope.clone());

        Self::add_to_address_index(
            &env,
            &DataKey::DelegatePermissions(delegate.clone()),
            &owner,
        );

        // Change in usable allowance caused by this (re-)grant. For a first
        // grant `old_remaining` is 0 so this equals the new total limit; for a
        // re-grant it reflects how much more (or less) the delegate can spend
        // than before.
        let remaining_delta = limit_total - old_remaining;

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("granted"),
                delegate.clone(),
            ),
            PermissionGrantedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                per_tx_limit: limit_per_tx,
                total_limit: limit_total,
                previous_spent,
                remaining_delta,
                expires_at_ledger,
                merchant_count: allowed_merchants.len(),
            },
        );

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("merc_list"),
                delegate.clone(),
            ),
            MerchantWhitelistChangedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                merchant_count: allowed_merchants.len(),
            },
        );

        // Issue #369: surface the granted function scope as its own event so an
        // indexer can tell a scoped grant from an unscoped one without reading
        // the scope back out of storage. Suppressed when the scope is carried
        // over unchanged (`re_grant_with_metadata`).
        if scope_changed {
            if let Some(ref scope) = scope {
                env.events().publish(
                    (symbol_short!("perm"), symbol_short!("scope")),
                    PermissionScopeUpdatedEvent {
                        owner: owner.clone(),
                        delegate: delegate.clone(),
                        target_contract: Some(scope.target_contract.clone()),
                        function_count: scope.allowed_function_symbols.len(),
                    },
                );
            }
        }

        let action = if re_grant {
            symbol_short!("regranted")
        } else {
            symbol_short!("granted")
        };
        Self::append_audit_log(&env, &owner, &delegate, owner.clone(), action);

        Ok(())
    }

    /// Grants a child permission under an existing permission, for agent
    /// hierarchies where a delegate needs to sub-delegate part of its own
    /// allowance to another agent (issue #332).
    ///
    /// Must be called by `parent_delegate` — the delegate of the parent
    /// permission `(parent_owner, parent_delegate)` — acting as the
    /// "owner" of the new child permission. The child is bounded by the
    /// parent: its `limit_total` cannot exceed the parent's remaining
    /// allowance, its `limit_per_tx` cannot exceed the parent's per-tx
    /// limit, and its expiry is clamped to the parent's expiry.
    ///
    /// A child never carries its own [`ScopedPermissionConfig`] (issue #369):
    /// function scoping is inherited from the parent chain at spend time, so a
    /// delegate cannot widen the authority its owner granted by handing an
    /// unscoped sub-delegation to a downstream agent.
    ///
    /// # Errors
    /// - [`PermissionError::InvalidTtl`] if `ttl_ledgers` is `0`.
    /// - [`PermissionError::ParentNotFound`] if the parent permission
    ///   doesn't exist.
    /// - [`PermissionError::PermissionPaused`] / [`PermissionError::Expired`]
    ///   if the parent isn't currently active.
    /// - [`PermissionError::ExceedsParentLimit`] if the requested child
    ///   limits exceed what the parent can back.
    /// - [`PermissionError::AlreadyGranted`] if a live permission or
    ///   ephemeral session already exists for `(parent_delegate,
    ///   child_delegate)`.
    pub fn grant_child(
        env: Env,
        parent_owner: Address,
        parent_delegate: Address,
        child_delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
    ) -> Result<(), PermissionError> {
        if ttl_ledgers == 0 {
            return Err(PermissionError::InvalidTtl);
        }

        parent_delegate.require_auth();

        if let Some(state) = env
            .storage()
            .instance()
            .get::<DataKey, PermissionPauseState>(&DataKey::GrantPauseState)
        {
            if state.grants_paused {
                return Err(PermissionError::GrantsPaused);
            }
        }

        let allow_self: bool = env
            .storage()
            .instance()
            .get(&DataKey::AllowSelfDelegation)
            .unwrap_or(false);
        if !allow_self && parent_delegate == child_delegate {
            return Err(PermissionError::SelfDelegationNotAllowed);
        }

        if limit_per_tx <= 0 || limit_total < limit_per_tx {
            return Err(PermissionError::InvalidParam);
        }

        // Validate merchant whitelist bounds and uniqueness.
        Self::validate_merchant_list(&env, &allowed_merchants)?;

        let parent_key = DataKey::Permission(parent_owner.clone(), parent_delegate.clone());
        let parent_record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&parent_key)
            .ok_or(PermissionError::ParentNotFound)?;

        if parent_record.status != PermissionStatus::Active {
            return Err(PermissionError::PermissionPaused);
        }
        let parent_expiry = Self::effective_expiry(&env, &parent_record);
        if env.ledger().sequence() >= parent_expiry {
            return Err(PermissionError::Expired);
        }

        let parent_remaining = recurring_quota::remaining(&env, &parent_record);
        if limit_total > parent_remaining || limit_per_tx > parent_record.limit_per_tx {
            return Err(PermissionError::ExceedsParentLimit);
        }
        // Enforce the maximum delegation hierarchy depth. A child's depth is
        // one greater than its parent's; reject before any state is written
        // so a chain can never exceed `MAX_HIERARCHY_DEPTH` levels.
        let parent_depth = Self::hierarchy_depth(&env, &parent_owner, &parent_delegate);
        let child_depth = parent_depth
            .checked_add(1)
            .ok_or(PermissionError::MaxDelegationDepthExceeded)?;
        if child_depth >= MAX_HIERARCHY_DEPTH {
            return Err(PermissionError::MaxDelegationDepthExceeded);
        }

        let requested_expiry = Self::grant_expiry_ledger(&env, ttl_ledgers)?;
        let expires_at_ledger = requested_expiry.min(parent_expiry);

        // Reject overwriting a live child grant or colliding with an
        // ephemeral session under the same (owner, delegate) pair.
        let child_key = DataKey::Permission(parent_delegate.clone(), child_delegate.clone());
        if env.storage().persistent().has(&child_key)
            || env.storage().temporary().has(&DataKey::EphemeralSession(
                parent_delegate.clone(),
                child_delegate.clone(),
            ))
        {
            return Err(PermissionError::AlreadyGranted);
        }

        let record = PermissionRecord {
            owner: parent_delegate.clone(),
            delegate: child_delegate.clone(),
            limit_total,
            spent: 0,
            limit_per_tx,
            allowed_merchants: allowed_merchants.clone(),
            status: PermissionStatus::Active,
            expires_at_ledger,
            created_at: env.ledger().timestamp(),
            not_before_ledger: 0,
            not_after_ledger: 0,
            epoch: Epoch::Daily,
            last_reset_ledger: env.ledger().sequence(),
            parent_owner: Some(parent_owner.clone()),
            parent_delegate: Some(parent_delegate.clone()),
        };

        env.storage().persistent().set(&child_key, &record);
        extend_persistent_ttl_if_needed(&env, &child_key);

        let epoch_key = DataKey::ExecutionEpoch(parent_delegate.clone(), child_delegate.clone());
        env.storage().persistent().set(
            &epoch_key,
            &EpochConfig {
                current_epoch: 0,
                epoch_started_ledger: env.ledger().sequence(),
            },
        );
        extend_persistent_ttl_if_needed(&env, &epoch_key);

        // Index the child under the parent's UserPermissions so
        // `get_permissions_by_owner(parent_delegate)` surfaces it.
        let user_perms_key = DataKey::UserPermissions(parent_delegate.clone());
        let mut child_delegates: Vec<Address> = env
            .storage()
            .persistent()
            .get(&user_perms_key)
            .unwrap_or(Vec::new(&env));
        if !child_delegates.contains(&child_delegate) {
            child_delegates.push_back(child_delegate.clone());
            env.storage()
                .persistent()
                .set(&user_perms_key, &child_delegates);
            extend_persistent_ttl_if_needed(&env, &user_perms_key);
        }

        Self::add_to_address_index(
            &env,
            &DataKey::DelegatePermissions(child_delegate.clone()),
            &parent_delegate,
        );
        // Record the child's hierarchy metadata so descendants can compute
        // their own depth without re-walking the whole parent chain.
        let root_owner = Self::hierarchy_root_owner(&env, &parent_owner, &parent_delegate);
        let hierarchy_key = DataKey::Hierarchy(parent_delegate.clone(), child_delegate.clone());
        env.storage().persistent().set(
            &hierarchy_key,
            &HierarchyMetadata {
                root_owner,
                parent_permission_id: None,
                depth_level: child_depth,
            },
        );
        extend_persistent_ttl_if_needed(&env, &hierarchy_key);

        let children_key = DataKey::Children(parent_owner, parent_delegate.clone());
        let mut children: Vec<Address> = env
            .storage()
            .persistent()
            .get(&children_key)
            .unwrap_or_else(|| Vec::new(&env));
        if !children.contains(&child_delegate) {
            children.push_back(child_delegate.clone());
            env.storage().persistent().set(&children_key, &children);
            extend_persistent_ttl_if_needed(&env, &children_key);
        }

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("granted"),
                child_delegate.clone(),
            ),
            PermissionGrantedEvent {
                owner: parent_delegate,
                delegate: child_delegate,
                per_tx_limit: limit_per_tx,
                total_limit: limit_total,
                previous_spent: 0,
                remaining_delta: limit_total,
                expires_at_ledger,
                merchant_count: allowed_merchants.len(),
            },
        );

        Ok(())
    }

    pub fn revoke(env: Env, owner: Address, delegate: Address) -> Result<(), PermissionError> {
        owner.require_auth();

        let key = DataKey::Permission(owner.clone(), delegate.clone());
        if let Some(mut record) = env
            .storage()
            .persistent()
            .get::<DataKey, PermissionRecord>(&key)
        {
            let user_perms_key = DataKey::UserPermissions(owner.clone());
            let mut delegates: Vec<Address> = env
                .storage()
                .persistent()
                .get(&user_perms_key)
                .unwrap_or(Vec::new(&env));
            if let Some(index) = delegates.first_index_of(&delegate) {
                delegates.remove(index);
                env.storage().persistent().set(&user_perms_key, &delegates);
                extend_persistent_ttl_if_needed(&env, &user_perms_key);
            }
            Self::remove_from_address_index(
                &env,
                &DataKey::DelegatePermissions(delegate.clone()),
                &owner,
            );

            record.status = PermissionStatus::Revoked;
            env.storage().persistent().set(&key, &record);
            extend_persistent_ttl_if_needed(&env, &key);
            env.storage()
                .persistent()
                .remove(&DataKey::PendingDecrement(owner.clone(), delegate.clone()));

            env.events().publish(
                (
                    symbol_short!("perm"),
                    symbol_short!("revoked"),
                    delegate.clone(),
                ),
                PermissionRevokedEvent {
                    owner: owner.clone(),
                    delegate: delegate.clone(),
                },
            );

            // Cascade: revoking a permission also revokes every child
            // permission granted under it (issue #332).
            Self::revoke_children(&env, &owner, &delegate);

            Ok(())
        } else {
            Err(PermissionError::PermissionNotFound)
        }
    }
    /// Returns the `depth_level` recorded for the permission keyed by
    /// `(owner, delegate)`, or `0` when no hierarchy metadata exists (i.e.
    /// the permission is a top-level grant).
    fn hierarchy_depth(env: &Env, owner: &Address, delegate: &Address) -> u32 {
        env.storage()
            .persistent()
            .get::<DataKey, HierarchyMetadata>(&DataKey::Hierarchy(owner.clone(), delegate.clone()))
            .map(|m| m.depth_level)
            .unwrap_or(0)
    }

    /// Returns the `root_owner` for the permission keyed by `(owner, delegate)`,
    /// falling back to `owner` itself when no hierarchy metadata exists.
    fn hierarchy_root_owner(env: &Env, owner: &Address, delegate: &Address) -> Address {
        env.storage()
            .persistent()
            .get::<DataKey, HierarchyMetadata>(&DataKey::Hierarchy(owner.clone(), delegate.clone()))
            .map(|m| m.root_owner)
            .unwrap_or_else(|| owner.clone())
    }

    /// Returns the recorded hierarchy metadata for a permission, if any.
    pub fn get_hierarchy_metadata(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Option<HierarchyMetadata> {
        env.storage()
            .persistent()
            .get(&DataKey::Hierarchy(owner, delegate))
    }

    /// Transfer a permission from one delegate to another, preserving spending limits and history.
    ///
    /// Atomically:
    /// 1. Verifies the owner authorizes the transfer
    /// 2. Checks that the old permission exists and is not revoked
    /// 3. Rejects when an active EphemeralSession exists for (owner, new_delegate)
    /// 4. Creates a new permission with the same limits/spending/merchants
    /// 5. Migrates MerchantAllowlist and TimeWindowRestriction to the new delegate
    /// 6. Revokes the old permission
    /// 7. Emits PermissionTransferredEvent with remaining allowance
    ///
    /// The new permission starts fresh with the same configuration but preserves
    /// the spent amount and remaining allowance from the old permission.
    pub fn transfer_permission(
        env: Env,
        owner: Address,
        old_delegate: Address,
        new_delegate: Address,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        // A quota cannot be copied into a second independent lifetime budget.
        if recurring_quota::load(&env, &owner, &old_delegate).is_some()
            || recurring_quota::load(&env, &owner, &new_delegate).is_some()
        {
            return Err(PermissionError::InvalidParam);
        }

        // Prevent self-transfer
        if old_delegate == new_delegate {
            return Err(PermissionError::InvalidParam);
        }

        // Check self-delegation is allowed if new delegate is owner
        let allow_self: bool = env
            .storage()
            .instance()
            .get(&DataKey::AllowSelfDelegation)
            .unwrap_or(false);
        if !allow_self && owner == new_delegate {
            return Err(PermissionError::SelfDelegationNotAllowed);
        }

        // Block transfer when new_delegate already has an active ephemeral session
        // under the same owner: the two records would share the (owner, new_delegate)
        // key space and the session's bounded budget would be bypassed.
        if env.storage().temporary().has(&DataKey::EphemeralSession(
            owner.clone(),
            new_delegate.clone(),
        )) {
            return Err(PermissionError::AlreadyGranted);
        }

        // Retrieve the old permission
        let old_key = DataKey::Permission(owner.clone(), old_delegate.clone());
        let old_record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&old_key)
            .ok_or(PermissionError::PermissionNotFound)?;

        // Reject if already revoked
        if old_record.status == PermissionStatus::Revoked {
            return Err(PermissionError::Unauthorized);
        }

        // Calculate remaining allowance
        let remaining_allowance = old_record.limit_total - old_record.spent;

        // Create new permission with same configuration but fresh expiry
        // Preserve the spent counter and epoch to maintain history
        let new_record = PermissionRecord {
            owner: owner.clone(),
            delegate: new_delegate.clone(),
            limit_total: old_record.limit_total,
            spent: old_record.spent,
            limit_per_tx: old_record.limit_per_tx,
            allowed_merchants: old_record.allowed_merchants.clone(),
            status: PermissionStatus::Active,
            expires_at_ledger: old_record.expires_at_ledger,
            created_at: env.ledger().timestamp(),
            not_before_ledger: old_record.not_before_ledger,
            not_after_ledger: old_record.not_after_ledger,
            epoch: old_record.epoch,
            last_reset_ledger: old_record.last_reset_ledger,
            parent_owner: old_record.parent_owner.clone(),
            parent_delegate: old_record.parent_delegate.clone(),
        };

        let new_key = DataKey::Permission(owner.clone(), new_delegate.clone());

        // Ensure new permission doesn't already exist
        if env.storage().persistent().has(&new_key) {
            return Err(PermissionError::InvalidParam);
        }

        // Issue #369: a transfer hands the same authority to a new delegate,
        // so the function scope has to travel with it. Forgetting it here
        // would silently escalate a scoped grant into an unscoped one.
        let inherited_scope: Option<ScopedPermissionConfig> =
            Self::load_scope(&env, &owner, &old_delegate);
        Self::store_scope(&env, &owner, &new_delegate, inherited_scope.clone());

        if let Some(ref scope) = inherited_scope {
            env.events().publish(
                (symbol_short!("perm"), symbol_short!("scope")),
                PermissionScopeUpdatedEvent {
                    owner: owner.clone(),
                    delegate: new_delegate.clone(),
                    target_contract: Some(scope.target_contract.clone()),
                    function_count: scope.allowed_function_symbols.len(),
                },
            );
        }

        // Migrate MerchantAllowlist from old_delegate to new_delegate so the
        // seller restriction travels with the authority.
        let old_allowlist_key = DataKey::MerchantAllowlist(owner.clone(), old_delegate.clone());
        let new_allowlist_key = DataKey::MerchantAllowlist(owner.clone(), new_delegate.clone());
        if let Some(allowlist) = env
            .storage()
            .persistent()
            .get::<DataKey, MerchantAllowlist>(&old_allowlist_key)
        {
            env.storage()
                .persistent()
                .set(&new_allowlist_key, &allowlist);
            extend_persistent_ttl_if_needed(&env, &new_allowlist_key);
            env.storage().persistent().remove(&old_allowlist_key);
        }

        // Migrate TimeWindowRestriction from old_delegate to new_delegate so
        // the business-hour restriction travels with the authority.
        let old_twr_key = DataKey::TimeWindowRestriction(owner.clone(), old_delegate.clone());
        let new_twr_key = DataKey::TimeWindowRestriction(owner.clone(), new_delegate.clone());
        if let Some(twr) = env
            .storage()
            .persistent()
            .get::<DataKey, TimeWindowRestriction>(&old_twr_key)
        {
            env.storage().persistent().set(&new_twr_key, &twr);
            extend_persistent_ttl_if_needed(&env, &new_twr_key);
            env.storage().persistent().remove(&old_twr_key);
        }

        let user_perms_key = DataKey::UserPermissions(owner.clone());
        let mut delegates: Vec<Address> = env
            .storage()
            .persistent()
            .get(&user_perms_key)
            .unwrap_or(Vec::new(&env));

        if let Some(index) = delegates.first_index_of(&old_delegate) {
            delegates.remove(index);
        }

        if !delegates.contains(&new_delegate) {
            delegates.push_back(new_delegate.clone());
        }
        env.storage().persistent().set(&user_perms_key, &delegates);
        extend_persistent_ttl_if_needed(&env, &user_perms_key);
        Self::remove_from_address_index(
            &env,
            &DataKey::DelegatePermissions(old_delegate.clone()),
            &owner,
        );
        Self::add_to_address_index(
            &env,
            &DataKey::DelegatePermissions(new_delegate.clone()),
            &owner,
        );

        // Store the new permission and extend its TTL.
        env.storage().persistent().set(&new_key, &new_record);
        extend_persistent_ttl_if_needed(&env, &new_key);

        // Revoke the old permission
        let mut revoked_record = old_record;
        revoked_record.status = PermissionStatus::Revoked;
        env.storage().persistent().set(&old_key, &revoked_record);
        env.storage()
            .persistent()
            .remove(&DataKey::PendingDecrement(
                owner.clone(),
                old_delegate.clone(),
            ));

        // Emit transfer event
        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("transf"),
                new_delegate.clone(),
            ),
            PermissionTransferredEvent {
                owner: owner.clone(),
                old_delegate,
                new_delegate: new_delegate.clone(),
                remaining_allowance,
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &new_delegate,
            owner.clone(),
            symbol_short!("transf"),
        );

        Ok(())
    }

    /// Renew a permission by extending its TTL without disruption.
    /// Owner extends the expiry ledger by the specified additional ledgers.
    /// Fails if permission is revoked or expired.
    pub fn renew_permission(
        env: Env,
        owner: Address,
        delegate: Address,
        additional_ledgers: u32,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        let key = DataKey::Permission(owner.clone(), delegate.clone());
        if let Some(mut record) = env
            .storage()
            .persistent()
            .get::<DataKey, PermissionRecord>(&key)
        {
            // Reject if already revoked
            if record.status == PermissionStatus::Revoked {
                return Err(PermissionError::Unauthorized);
            }

            // Reject if already expired
            if env.ledger().sequence() >= record.expires_at_ledger {
                return Err(PermissionError::Expired);
            }

            // Store old expiry for audit log
            let old_expires = record.expires_at_ledger;

            // Extend TTL, explicitly signalling rather than silently
            // saturating if the extension would overflow u32.
            record.expires_at_ledger = match old_expires.checked_add(additional_ledgers) {
                Some(new_expiry) => new_expiry,
                None => {
                    env.events().publish(
                        (
                            symbol_short!("perm"),
                            symbol_short!("exp_cap"),
                            delegate.clone(),
                        ),
                        PermissionExpiryCappedEvent {
                            owner: owner.clone(),
                            delegate: delegate.clone(),
                            capped_at: u32::MAX,
                        },
                    );
                    u32::MAX
                }
            };

            // Persist the updated record (spent counter preserved)
            env.storage().persistent().set(&key, &record);

            // Publish renewal event
            env.events().publish(
                (
                    symbol_short!("perm"),
                    symbol_short!("renewed"),
                    delegate.clone(),
                ),
                (
                    owner.clone(),
                    delegate.clone(),
                    old_expires,
                    record.expires_at_ledger,
                ),
            );

            Self::append_audit_log(
                &env,
                &owner,
                &delegate,
                owner.clone(),
                symbol_short!("renewed"),
            );

            Ok(())
        } else {
            Err(PermissionError::PermissionNotFound)
        }
    }

    /// Directly sets a new absolute expiry ledger for a permission (issue #102).
    ///
    /// Unlike `renew_permission` (which adds ledgers), this sets the expiry to an
    /// exact ledger sequence number. Useful for setting a precise deadline rather
    /// than extending relatively.
    ///
    /// # Errors
    /// - [`PermissionError::PermissionNotFound`] if no permission exists for `(owner, delegate)`
    /// - [`PermissionError::Unauthorized`] if permission is already revoked
    /// - [`PermissionError::InvalidParam`] if `new_expiry` is not greater than the current ledger
    pub fn update_expiry(
        env: Env,
        owner: Address,
        delegate: Address,
        new_expiry: u32,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        // Validate: new_expiry must be strictly in the future
        if new_expiry <= env.ledger().sequence() {
            return Err(PermissionError::InvalidParam);
        }

        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let mut record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;

        // Cannot update a revoked permission
        if record.status == PermissionStatus::Revoked {
            return Err(PermissionError::Unauthorized);
        }

        let old_expiry = record.expires_at_ledger;
        record.expires_at_ledger = new_expiry;
        env.storage().persistent().set(&key, &record);

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("exp_upd"),
                delegate.clone(),
            ),
            PermissionExpiryUpdatedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                old_expiry,
                new_expiry,
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &delegate,
            owner.clone(),
            symbol_short!("exp_upd"),
        );

        Ok(())
    }

    /// Requires that `caller` is authorized and matches the stored admin.
    /// Returns `PermissionError::NotInitialized` (never panics) if
    /// `set_admin` has not yet been called, and `Unauthorized` if `caller`
    /// is not the stored admin.
    fn require_admin(env: &Env, caller: &Address) -> Result<Address, PermissionError> {
        let stored_admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(PermissionError::NotInitialized)?;
        caller.require_auth();
        if *caller != stored_admin {
            return Err(PermissionError::Unauthorized);
        }
        Ok(stored_admin)
    }

    /// Computes an absolute expiry ledger as `current_sequence + ttl_ledgers`,
    /// returning [`PermissionError::InvalidExpiry`] instead of overflow-panicking
    /// when `ttl_ledgers` is large enough to push the sum past `u32::MAX`.
    fn grant_expiry_ledger(env: &Env, ttl_ledgers: u32) -> Result<u32, PermissionError> {
        compute_expiry_ledger(env.ledger().sequence(), ttl_ledgers)
    }

    fn add_to_address_index(env: &Env, key: &DataKey, address: &Address) {
        let mut addresses: Vec<Address> = env
            .storage()
            .persistent()
            .get(key)
            .unwrap_or_else(|| Vec::new(env));
        if !addresses.contains(address) {
            addresses.push_back(address.clone());
            env.storage().persistent().set(key, &addresses);
            extend_persistent_ttl_if_needed(env, key);
        }
    }

    fn remove_from_address_index(env: &Env, key: &DataKey, address: &Address) {
        let mut addresses: Vec<Address> = env
            .storage()
            .persistent()
            .get(key)
            .unwrap_or_else(|| Vec::new(env));
        if let Some(index) = addresses.first_index_of(address) {
            addresses.remove(index);
            env.storage().persistent().set(key, &addresses);
        }
    }

    /// Validates the merchant whitelist:
    /// - Must not exceed `MAX_MERCHANTS_PER_PERMISSION` entries.
    /// - Must not contain duplicate addresses.
    fn validate_merchant_list(env: &Env, merchants: &Vec<Address>) -> Result<(), PermissionError> {
        if merchants.len() > MAX_MERCHANTS_PER_PERMISSION {
            return Err(PermissionError::InvalidParam);
        }
        let mut seen: Vec<Address> = Vec::new(env);
        for m in merchants.iter() {
            if seen.contains(&m) {
                return Err(PermissionError::InvalidParam);
            }
            seen.push_back(m);
        }
        Ok(())
    }

    /// Validates a function scope (issue #369):
    /// - `allowed_function_symbols` must be non-empty, since an empty list is
    ///   indistinguishable from "no scope" to a reader and would leave the
    ///   record fail-closed with no way to ever spend.
    /// - Must not exceed `MAX_FUNCTIONS_PER_PERMISSION` entries.
    /// - Must not contain duplicate symbols.
    fn validate_scope_config(
        env: &Env,
        scope: &ScopedPermissionConfig,
    ) -> Result<(), PermissionError> {
        let functions = &scope.allowed_function_symbols;
        if functions.is_empty() || functions.len() > MAX_FUNCTIONS_PER_PERMISSION {
            return Err(PermissionError::InvalidParam);
        }
        let mut seen: Vec<Symbol> = Vec::new(env);
        for f in functions.iter() {
            if seen.contains(&f) {
                return Err(PermissionError::InvalidParam);
            }
            seen.push_back(f);
        }
        Ok(())
    }

    /// Recursively revokes every child permission granted under
    /// `(owner, delegate)` via `grant_child`.
    fn revoke_children(env: &Env, owner: &Address, delegate: &Address) {
        let children_key = DataKey::Children(owner.clone(), delegate.clone());
        let children: Vec<Address> = env
            .storage()
            .persistent()
            .get(&children_key)
            .unwrap_or_else(|| Vec::new(env));

        for child_delegate in children.iter() {
            let child_key = DataKey::Permission(delegate.clone(), child_delegate.clone());
            if let Some(mut child_record) = env
                .storage()
                .persistent()
                .get::<DataKey, PermissionRecord>(&child_key)
            {
                if child_record.status != PermissionStatus::Revoked {
                    child_record.status = PermissionStatus::Revoked;
                    env.storage().persistent().set(&child_key, &child_record);
                    env.events().publish(
                        (
                            symbol_short!("perm"),
                            symbol_short!("revoked"),
                            child_delegate.clone(),
                        ),
                        PermissionRevokedEvent {
                            owner: delegate.clone(),
                            delegate: child_delegate.clone(),
                        },
                    );
                }
                Self::remove_from_address_index(
                    env,
                    &DataKey::DelegatePermissions(child_delegate.clone()),
                    delegate,
                );
                Self::revoke_children(env, delegate, &child_delegate);
            }
        }
    }

    /// Walks the `parent_owner`/`parent_delegate` chain of a permission
    /// record, returning the minimum `expires_at_ledger` across the record
    /// itself and every ancestor. A child permission is only ever
    /// spendable up to the earliest expiry in its lineage, so a parent
    /// that expires naturally (by ledger, without an explicit `revoke`)
    /// also caps every descendant's effective liveness — closing the gap
    /// where only explicit revocation cascaded but natural expiry did not.
    ///
    /// Bounded to 32 hops to guard against a pathological/cyclic parent
    /// chain; real chains are expected to be a handful of levels deep.
    fn effective_expiry(env: &Env, record: &PermissionRecord) -> u32 {
        let mut min_expiry = record.expires_at_ledger;
        let mut next_parent = match (record.parent_owner.clone(), record.parent_delegate.clone()) {
            (Some(p_owner), Some(p_delegate)) => Some((p_owner, p_delegate)),
            _ => None,
        };

        let mut hops = 0u32;
        while let Some((p_owner, p_delegate)) = next_parent {
            if hops >= 32 {
                break;
            }
            hops += 1;

            let parent_key = DataKey::Permission(p_owner, p_delegate);
            let parent_record: PermissionRecord = match env.storage().persistent().get(&parent_key)
            {
                Some(r) => r,
                None => break,
            };

            if parent_record.expires_at_ledger < min_expiry {
                min_expiry = parent_record.expires_at_ledger;
            }

            next_parent = match (
                parent_record.parent_owner.clone(),
                parent_record.parent_delegate.clone(),
            ) {
                (Some(p_owner), Some(p_delegate)) => Some((p_owner, p_delegate)),
                _ => None,
            };
        }

        min_expiry
    }

    /// Validates the child permission's remaining limit, and then walks the parent
    /// chain validating that each ancestor also has sufficient remaining allowance.
    fn validate_chain(
        env: &Env,
        record: &PermissionRecord,
        amount: i128,
    ) -> Result<(), PermissionError> {
        let remaining = recurring_quota::remaining(env, record);
        if amount <= 0 {
            return Err(PermissionError::InvalidParam);
        }
        if amount > remaining {
            return Err(PermissionError::ExceedsTotalLimit);
        }

        let mut next_parent = match (record.parent_owner.clone(), record.parent_delegate.clone()) {
            (Some(p_owner), Some(p_delegate)) => Some((p_owner, p_delegate)),
            _ => None,
        };

        while let Some((p_owner, p_delegate)) = next_parent {
            let parent_key = DataKey::Permission(p_owner, p_delegate);
            let parent_record: PermissionRecord = env
                .storage()
                .persistent()
                .get(&parent_key)
                .ok_or(PermissionError::ParentNotFound)?;

            // #846: every ancestor must itself be live. Pausing, revoking or
            // expiring a parent immediately blocks spends by its descendants.
            match parent_record.status {
                PermissionStatus::Active => {}
                PermissionStatus::Paused => return Err(PermissionError::PermissionPaused),
                PermissionStatus::Expired => return Err(PermissionError::Expired),
                PermissionStatus::Revoked => return Err(PermissionError::Unauthorized),
            }
            if env.ledger().sequence() >= Self::effective_expiry(env, &parent_record) {
                return Err(PermissionError::Expired);
            }

            let parent_remaining = recurring_quota::remaining(env, &parent_record);
            if amount > parent_remaining {
                return Err(PermissionError::ExceedsParentLimit);
            }

            next_parent = match (
                parent_record.parent_owner.clone(),
                parent_record.parent_delegate.clone(),
            ) {
                (Some(pp_owner), Some(pp_delegate)) => Some((pp_owner, pp_delegate)),
                _ => None,
            };
        }

        Ok(())
    }

    pub fn can_spend(
        env: Env,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
    ) -> Result<(), PermissionError> {
        // No invocation is stated here, so a scoped grant fails closed in
        // `check_function_scope` rather than slipping through unchecked
        // (issue #369).
        Self::can_spend_scoped(env, owner, delegate, amount, merchant, None, None)
    }

    /// [`Self::can_spend`] extended with the invocation being authorized
    /// (issue #369).
    ///
    /// When the `(owner, delegate)` record carries a [`ScopedPermissionConfig`],
    /// `target_contract` and `invoked_function` must both be supplied and
    /// must both be authorized; otherwise the spend is rejected with
    /// [`PermissionError::UnauthorizedFunction`]. For an unscoped grant the
    /// extra arguments are ignored and the result is identical to
    /// [`Self::can_spend`].
    ///
    /// Scoping is evaluated *before* the limit checks so an unauthorized
    /// entrypoint reports the authorization failure rather than an incidental
    /// amount/merchant error, and so an unauthorized entrypoint is rejected
    /// even when it would otherwise have failed for another reason.
    // Reason: Soroban ABI entry point — signature is part of the published
    // on-chain ABI and cannot be restructured without a breaking change.
    #[allow(clippy::too_many_arguments)]
    pub fn can_spend_scoped(
        env: Env,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
        target_contract: Option<Address>,
        invoked_function: Option<Symbol>,
    ) -> Result<(), PermissionError> {
        let session_key = DataKey::EphemeralSession(owner.clone(), delegate.clone());
        if let Some(session) = env
            .storage()
            .temporary()
            .get::<_, EphemeralSessionState>(&session_key)
        {
            if let Some(function) = invoked_function.as_ref() {
                let requested_operation = OperationScope::from_function(&env, function)
                    .ok_or(PermissionError::UnauthorizedScope)?;
                if !validate_operation_scope(session.config.granted_scopes, requested_operation) {
                    return Err(PermissionError::UnauthorizedScope);
                }
            } else if session.config.granted_scopes != OperationScope::AllOperations as u32 {
                // The legacy spend entrypoint has no operation name. It is
                // retained only for unrestricted session keys; scoped keys
                // must use execute_spend_scoped and state the operation.
                return Err(PermissionError::UnauthorizedScope);
            }
            let current_ledger = env.ledger().sequence();
            if current_ledger > session.config.valid_until_ledger {
                return Err(PermissionError::Expired);
            }
            // Issue #566: timestamp-based expiration invariant check.
            verify_session_active(&session.config, env.ledger().timestamp())?;
            if amount <= 0 {
                return Err(PermissionError::InvalidParam);
            }
            let next_spent = session
                .spent
                .checked_add(amount)
                .ok_or(PermissionError::ExceedsTotalLimit)?;
            if next_spent > session.config.max_spend_per_session {
                return Err(PermissionError::ExceedsTotalLimit);
            }
            return Ok(());
        }

        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let record: PermissionRecord = match env.storage().persistent().get(&key) {
            Some(r) => r,
            None => return Err(PermissionError::PermissionNotFound),
        };

        // Issue #369: enforce the function scope (and every ancestor's scope)
        // before any amount is committed.
        Self::check_function_scope(
            &env,
            &owner,
            &delegate,
            &record,
            target_contract.as_ref(),
            &invoked_function,
        )?;

        match record.status {
            PermissionStatus::Active => {}
            PermissionStatus::Paused => return Err(PermissionError::PermissionPaused),
            PermissionStatus::Expired => return Err(PermissionError::Expired),
            PermissionStatus::Revoked => return Err(PermissionError::Unauthorized),
        }

        // Bound liveness by the full ancestor chain: a parent that expired
        // naturally (by ledger, without an explicit revoke) also expires
        // this child, even though this record's own `expires_at_ledger`
        // hasn't been reached yet.
        if env.ledger().sequence() >= Self::effective_expiry(&env, &record) {
            return Err(PermissionError::Expired);
        }

        Self::check_active_window(&env, &record)?;

        if amount > record.limit_per_tx {
            return Err(PermissionError::ExceedsPerTxLimit);
        }

        Self::validate_chain(&env, &record, amount)?;

        if !record.allowed_merchants.is_empty() {
            let mut allowed = false;
            for m in record.allowed_merchants.iter() {
                if m == merchant {
                    allowed = true;
                    break;
                }
            }
            if !allowed {
                return Err(PermissionError::MerchantNotAllowed);
            }
        }

        Self::check_merchant_allowlist(&env, &owner, &delegate, &merchant)?;

        // Issue #315: reject spends outside the configured business-hour /
        // day-of-week window, if one is set for this delegation.
        Self::check_time_window(&env, &owner, &delegate)?;

        Ok(())
    }

    /// Enforces a permission's calendar activation window (issue: calendar
    /// bounded spending grants). Rejects spends before `not_before_ledger`
    /// with `GrantNotYetActive` and after `not_after_ledger` with `Expired`.
    /// A `not_before_ledger`/`not_after_ledger` of `0` means "unbounded".
    fn check_active_window(env: &Env, record: &PermissionRecord) -> Result<(), PermissionError> {
        let current = env.ledger().sequence();
        if record.not_before_ledger != 0 && current < record.not_before_ledger {
            return Err(PermissionError::GrantNotYetActive);
        }
        if record.not_after_ledger != 0 && current > record.not_after_ledger {
            return Err(PermissionError::Expired);
        }
        Ok(())
    }

    /// Enforces the function scope of `(owner, delegate)` and of every
    /// ancestor it was granted under (issue #369).
    ///
    /// The chain walk is what closes lateral privilege escalation: a
    /// `grant_child` sub-delegation inherits its parent's scope, so a delegate
    /// holding `only escrow.fund` cannot hand a downstream agent a broader
    /// (or absent) scope by leaving the child unscoped. A missing ancestor
    /// ends the walk — `validate_chain` already reports a genuinely missing
    /// parent separately, and an unverifiable ancestor must not widen the
    /// effective scope.
    ///
    /// Every scope in the chain must authorize the same invocation, so the
    /// effective scope is the intersection of the lineage rather than the
    /// narrowest-looking single link.
    #[allow(clippy::too_many_arguments)]
    fn check_function_scope(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        record: &PermissionRecord,
        target_contract: Option<&Address>,
        invoked_function: &Option<Symbol>,
    ) -> Result<(), PermissionError> {
        Self::enforce_single_scope(
            &Self::load_scope(env, owner, delegate),
            target_contract,
            invoked_function,
        )?;

        let mut next_parent = match (record.parent_owner.clone(), record.parent_delegate.clone()) {
            (Some(p_owner), Some(p_delegate)) => Some((p_owner, p_delegate)),
            _ => None,
        };

        let mut hops = 0u32;
        while let Some((p_owner, p_delegate)) = next_parent {
            if hops >= 32 {
                break;
            }
            hops += 1;

            let parent_key = DataKey::Permission(p_owner.clone(), p_delegate.clone());
            let parent_record: PermissionRecord = match env.storage().persistent().get(&parent_key)
            {
                Some(r) => r,
                None => break,
            };

            Self::enforce_single_scope(
                &Self::load_scope(env, &p_owner, &p_delegate),
                target_contract,
                invoked_function,
            )?;

            next_parent = match (
                parent_record.parent_owner.clone(),
                parent_record.parent_delegate.clone(),
            ) {
                (Some(p_owner), Some(p_delegate)) => Some((p_owner, p_delegate)),
                _ => None,
            };
        }

        Ok(())
    }

    /// Applies a single pair's scope to one invocation. An absent scope is
    /// vacuously satisfied; a present one requires the invocation to name the
    /// scoped contract and one of its allowed function symbols.
    fn enforce_single_scope(
        scope: &Option<ScopedPermissionConfig>,
        target_contract: Option<&Address>,
        invoked_function: &Option<Symbol>,
    ) -> Result<(), PermissionError> {
        let scope = match scope {
            None => return Ok(()),
            Some(scope) => scope,
        };

        // Fail closed: a scoped grant is only spendable through an entrypoint
        // that names the contract and the function being invoked.
        let target = target_contract.ok_or(PermissionError::UnauthorizedFunction)?;
        let invoked = invoked_function
            .clone()
            .ok_or(PermissionError::UnauthorizedFunction)?;

        if *target != scope.target_contract {
            return Err(PermissionError::UnauthorizedFunction);
        }
        if !scope.allowed_function_symbols.contains(&invoked) {
            return Err(PermissionError::UnauthorizedFunction);
        }
        Ok(())
    }

    /// Rejects a spend to `merchant` when the `(owner, delegate)` pair has an
    /// enabled seller allowlist that does not contain it (issue #296). Runs
    /// from `can_spend`, so direct and relayed spends are both covered.
    fn check_merchant_allowlist(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        merchant: &Address,
    ) -> Result<(), PermissionError> {
        if let Some(allowlist) = env
            .storage()
            .persistent()
            .get::<DataKey, MerchantAllowlist>(&DataKey::MerchantAllowlist(
                owner.clone(),
                delegate.clone(),
            ))
        {
            if allowlist.is_enabled && !allowlist.merchants.contains(merchant) {
                return Err(PermissionError::MerchantNotAllowed);
            }
        }
        Ok(())
    }

    /// Sets the seller-specific allowlist for a sensitive `(owner, delegate)`
    /// delegation (issue #296). Must be authorized by the owner, and a
    /// permission must already exist for the pair.
    ///
    /// While `is_enabled` is true, spends to any merchant not in `merchants`
    /// fail with [`PermissionError::MerchantNotAllowed`]. `merchants` must
    /// contain no duplicates and at most `MAX_MERCHANTS_PER_PERMISSION`
    /// entries, otherwise [`PermissionError::InvalidParam`] is returned.
    /// Loads `(owner, delegate)`'s permission record and rejects terminal
    /// (`Revoked`, `Expired`) or ledger-expired grants (issue #935).
    fn load_live_permission(
        env: &Env,
        owner: &Address,
        delegate: &Address,
    ) -> Result<PermissionRecord, PermissionError> {
        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;
        match record.status {
            PermissionStatus::Revoked => return Err(PermissionError::Unauthorized),
            PermissionStatus::Expired => return Err(PermissionError::Expired),
            PermissionStatus::Active | PermissionStatus::Paused => {}
        }
        if env.ledger().sequence() >= Self::effective_expiry(env, &record) {
            return Err(PermissionError::Expired);
        }
        Ok(record)
    }

    pub fn set_merchant_allowlist(
        env: Env,
        owner: Address,
        delegate: Address,
        is_enabled: bool,
        merchants: Vec<Address>,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        Self::load_live_permission(&env, &owner, &delegate)?;

        Self::validate_merchant_list(&env, &merchants)?;

        let merchant_count = merchants.len();
        let allowlist_key = DataKey::MerchantAllowlist(owner.clone(), delegate.clone());
        env.storage().persistent().set(
            &allowlist_key,
            &MerchantAllowlist {
                is_enabled,
                merchants,
            },
        );
        extend_persistent_ttl_if_needed(&env, &allowlist_key);

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("allowlst"),
                delegate.clone(),
            ),
            MerchantAllowlistUpdatedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                is_enabled,
                merchant_count,
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &delegate,
            owner.clone(),
            symbol_short!("allowlst"),
        );

        Ok(())
    }

    /// Returns the seller allowlist configured for `(owner, delegate)`, if any.
    pub fn get_merchant_allowlist(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Option<MerchantAllowlist> {
        env.storage()
            .persistent()
            .get(&DataKey::MerchantAllowlist(owner, delegate))
    }

    /// Configures (or replaces) the business-hour / day-of-week restriction
    /// for a `(owner, delegate)` delegation (issue #315). Owner-authorized;
    /// a permission must already exist for the pair.
    ///
    /// `start_hour_utc` and `end_hour_utc` must each be `< 24`.
    /// `allowed_days_bitmap` must only use bits 0-6 (Mon-Sun); any of bits
    /// 7-31 set is rejected as [`PermissionError::InvalidParam`].
    pub fn set_time_window_restriction(
        env: Env,
        owner: Address,
        delegate: Address,
        start_hour_utc: u32,
        end_hour_utc: u32,
        allowed_days_bitmap: u32,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        Self::load_live_permission(&env, &owner, &delegate)?;

        if start_hour_utc >= 24 || end_hour_utc >= 24 || (allowed_days_bitmap & !0x7F) != 0 {
            return Err(PermissionError::InvalidParam);
        }

        let time_window_key = DataKey::TimeWindowRestriction(owner.clone(), delegate.clone());
        env.storage().persistent().set(
            &time_window_key,
            &TimeWindowRestriction {
                start_hour_utc,
                end_hour_utc,
                allowed_days_bitmap,
            },
        );
        extend_persistent_ttl_if_needed(&env, &time_window_key);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("timewin")),
            TimeWindowRestrictionSetEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                start_hour_utc,
                end_hour_utc,
                allowed_days_bitmap,
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &delegate,
            owner.clone(),
            symbol_short!("timewin"),
        );

        Ok(())
    }

    /// Sets, replaces, or clears the function scope of an existing delegation
    /// (issue #369).
    ///
    /// Owner-authorized, mirroring [`Self::set_merchant_allowlist`]: the scope
    /// is a narrowing of the delegate's authority, so only the owner may set
    /// it. Passing `None` clears the scope and returns the delegation to
    /// unscoped behaviour, which is how an owner widens authority again after
    /// a period of tight scoping — a deliberate, observable act that emits
    /// [`PermissionScopeUpdatedEvent`] with a zero `function_count`.
    ///
    /// # Errors
    /// - [`PermissionError::PermissionNotFound`] if no permission exists for
    ///   the pair.
    /// - [`PermissionError::Unauthorized`] if the permission is revoked.
    /// - [`PermissionError::Expired`] if the permission is expired.
    /// - [`PermissionError::InvalidParam`] if `scope` is malformed (see
    ///   `MAX_FUNCTIONS_PER_PERMISSION`).
    pub fn set_permission_scope(
        env: Env,
        owner: Address,
        delegate: Address,
        scope: Option<ScopedPermissionConfig>,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        Self::load_live_permission(&env, &owner, &delegate)?;

        if let Some(ref s) = scope {
            Self::validate_scope_config(&env, s)?;
        }

        Self::store_scope(&env, &owner, &delegate, scope.clone());

        let (target_contract, function_count) = match &scope {
            Some(s) => (
                Some(s.target_contract.clone()),
                s.allowed_function_symbols.len(),
            ),
            // A cleared scope names no target contract.
            None => (None, 0),
        };

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("scope")),
            PermissionScopeUpdatedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                target_contract,
                function_count,
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &delegate,
            owner.clone(),
            symbol_short!("scope"),
        );

        Ok(())
    }

    /// Removes any business-hour restriction configured for `(owner,
    /// delegate)` (issue #315). A no-op (not an error) when none was set.
    pub fn clear_time_window_restriction(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Result<(), PermissionError> {
        owner.require_auth();
        env.storage()
            .persistent()
            .remove(&DataKey::TimeWindowRestriction(owner, delegate));
        Ok(())
    }

    /// Returns the business-hour restriction configured for `(owner,
    /// delegate)`, if any (issue #315).
    pub fn get_time_window_restriction(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Option<TimeWindowRestriction> {
        env.storage()
            .persistent()
            .get(&DataKey::TimeWindowRestriction(owner, delegate))
    }

    /// Rejects a spend made outside the delegation's configured business-hour
    /// window (issue #315). No-op when no restriction is configured.
    ///
    /// The current UTC hour-of-day and Mon-Sun weekday are derived directly
    /// from `env.ledger().timestamp()` (seconds since the Unix epoch, which
    /// was a Thursday): `weekday = (days_since_epoch + 3) % 7` maps
    /// Monday -> 0 ... Sunday -> 6, and `hour = (timestamp % 86400) / 3600`.
    fn check_time_window(
        env: &Env,
        owner: &Address,
        delegate: &Address,
    ) -> Result<(), PermissionError> {
        let restriction: TimeWindowRestriction =
            match env
                .storage()
                .persistent()
                .get(&DataKey::TimeWindowRestriction(
                    owner.clone(),
                    delegate.clone(),
                )) {
                Some(r) => r,
                None => return Ok(()),
            };

        let timestamp = env.ledger().timestamp();
        let days_since_epoch = timestamp / 86_400;
        let seconds_of_day = timestamp % 86_400;
        let weekday = ((days_since_epoch + 3) % 7) as u32;
        let hour = (seconds_of_day / 3_600) as u32;

        let day_bit = 1u32 << weekday;
        if restriction.allowed_days_bitmap & day_bit == 0 {
            return Err(PermissionError::OutsideAuthorizedWindow);
        }

        if restriction.start_hour_utc != restriction.end_hour_utc {
            let in_window = if restriction.start_hour_utc < restriction.end_hour_utc {
                hour >= restriction.start_hour_utc && hour < restriction.end_hour_utc
            } else {
                // Overnight window wrapping past midnight (e.g. 22 -> 6).
                hour >= restriction.start_hour_utc || hour < restriction.end_hour_utc
            };
            if !in_window {
                return Err(PermissionError::OutsideAuthorizedWindow);
            }
        }

        Ok(())
    }

    /// Returns the [`ScopedPermissionConfig`] attached to `(owner, delegate)`,
    /// or `None` when the delegation is unscoped or unknown (issue #369).
    pub fn get_permission_scope(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Option<ScopedPermissionConfig> {
        Self::load_scope(&env, &owner, &delegate)
    }

    pub fn execute_spend(
        env: Env,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
    ) -> Result<(), PermissionError> {
        delegate.require_auth();

        Self::execute_spend_impl(env, owner, delegate, amount, merchant, None, None)
    }

    /// Executes a spend on behalf of a permission restricted to specific
    /// contract entrypoints (issue #369).
    ///
    /// Identical to [`Self::execute_spend`] except that it states *what* is
    /// being invoked. For a grant carrying a [`ScopedPermissionConfig`] this
    /// is the only entrypoint that can succeed: `target_contract` must equal
    /// the scoped contract and `invoked_function` must be one of
    /// `allowed_function_symbols`, otherwise the spend is rejected with
    /// [`PermissionError::UnauthorizedFunction`] and no allowance moves. For
    /// an unscoped grant the two extra arguments are simply ignored.
    // Reason: Soroban ABI entry point — signature is part of the published
    // on-chain ABI and cannot be restructured without a breaking change.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_spend_scoped(
        env: Env,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
        target_contract: Option<Address>,
        invoked_function: Option<Symbol>,
    ) -> Result<(), PermissionError> {
        delegate.require_auth();

        Self::execute_spend_impl(
            env,
            owner,
            delegate,
            amount,
            merchant,
            target_contract,
            invoked_function,
        )
    }

    /// Shared implementation for [`Self::execute_spend`] and
    /// [`Self::execute_spend_scoped`]. `target_contract` / `invoked_function`
    /// are forwarded to `can_spend_scoped` so both entrypoints run the exact
    /// same authorization, velocity and accounting sequence.
    #[allow(clippy::too_many_arguments)]
    fn execute_spend_impl(
        env: Env,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
        target_contract: Option<Address>,
        invoked_function: Option<Symbol>,
    ) -> Result<(), PermissionError> {
        // Propagate the precise reason (expired, over-limit, wrong merchant,
        // unauthorized function, …) to the caller instead of panicking with
        // an opaque string.
        Self::can_spend_scoped(
            env.clone(),
            owner.clone(),
            delegate.clone(),
            amount,
            merchant.clone(),
            target_contract,
            invoked_function,
        )?;

        let result = match Self::apply_ephemeral_session_spend(&env, &owner, &delegate, amount)? {
            Some(result) => result,
            None => {
                // #54: Velocity check — reject if min_spend_interval has not yet elapsed
                // since the last recorded spend ledger for this (owner, delegate) pair.
                Self::check_velocity(&env, &owner, &delegate)?;

                // #368: Rolling-window cap — reject if this spend would push the
                // pair's cumulative spend within the current window past the cap.
                Self::check_rolling_window(&env, &owner, &delegate, amount)?;

                Self::apply_spend(&env, &owner, &delegate, amount)?
            }
        };

        // Emit after successful spend only (issue #99).
        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("spent"),
                delegate.clone(),
            ),
            PermissionSpendEvent {
                owner,
                delegate,
                merchant,
                amount,
                remaining: result.remaining_allowance,
            },
        );

        Ok(())
    }

    /// Applies session spending without creating persistent accounting state.
    fn apply_ephemeral_session_spend(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        amount: i128,
    ) -> Result<Option<SpendExecutionResult>, PermissionError> {
        let key = DataKey::EphemeralSession(owner.clone(), delegate.clone());
        let Some(mut session) = env
            .storage()
            .temporary()
            .get::<_, EphemeralSessionState>(&key)
        else {
            return Ok(None);
        };

        let current_ledger = env.ledger().sequence();
        if current_ledger > session.config.valid_until_ledger {
            return Err(PermissionError::Expired);
        }
        // Issue #566: timestamp-based expiration invariant check.
        verify_session_active(&session.config, env.ledger().timestamp())?;
        if amount <= 0 {
            return Err(PermissionError::InvalidParam);
        }
        let next_spent = session
            .spent
            .checked_add(amount)
            .ok_or(PermissionError::ExceedsTotalLimit)?;
        if next_spent > session.config.max_spend_per_session {
            return Err(PermissionError::ExceedsTotalLimit);
        }

        session.spent = next_spent;
        env.storage().temporary().set(&key, &session);

        Ok(Some(SpendExecutionResult {
            remaining_allowance: session.config.max_spend_per_session - next_spent,
            new_spend_ledger: current_ledger,
        }))
    }

    /// Keeps relayer entrypoints from applying persistent-grant accounting to
    /// an ephemeral session, while still enforcing its ledger expiry.
    fn reject_ephemeral_relayer_spend(
        env: &Env,
        owner: &Address,
        delegate: &Address,
    ) -> Result<(), PermissionError> {
        let key = DataKey::EphemeralSession(owner.clone(), delegate.clone());
        if let Some(session) = env
            .storage()
            .temporary()
            .get::<_, EphemeralSessionState>(&key)
        {
            if env.ledger().sequence() > session.config.valid_until_ledger {
                return Err(PermissionError::Expired);
            }
            // Issue #566: timestamp-based expiration invariant check.
            verify_session_active(&session.config, env.ledger().timestamp())?;
            return Err(PermissionError::EphemeralRelayerUnsupported);
        }
        Ok(())
    }

    /// Shared helper that applies a validated spend to the child permission
    /// record and then walks the parent chain, decrementing each ancestor's
    /// allowance by the same `amount` (issue #55 / #332).
    ///
    /// Callers must run all policy checks first. This helper independently
    /// rechecks the current allowance before mutating storage.
    ///
    /// Rechecks and persists the spend atomically against the latest stored record.
    /// Resets a legacy (`Epoch`-based) record's `spent` counter when its
    /// epoch window has elapsed (issue #11, extended to ancestors in #846).
    fn reset_legacy_epoch(env: &Env, record: &mut PermissionRecord) {
        let current_ledger = env.ledger().sequence();
        let ledgers_since_reset = current_ledger.saturating_sub(record.last_reset_ledger);
        let window = match record.epoch {
            Epoch::Daily => 17_280,
            Epoch::Weekly => 120_960,
            Epoch::Monthly => 518_400,
        };
        if ledgers_since_reset >= window {
            record.spent = 0;
            record.last_reset_ledger = current_ledger;
        }
    }

    fn apply_spend(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        amount: i128,
    ) -> Result<SpendExecutionResult, PermissionError> {
        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let mut record: PermissionRecord = env.storage().persistent().get(&key).unwrap();

        if !recurring_quota::consume(env, &mut record, amount)? {
            // Reset spent when crossing an epoch boundary (issue #11).
            Self::reset_legacy_epoch(env, &mut record);

            if amount <= 0 {
                return Err(PermissionError::InvalidParam);
            }
            let new_spent = record
                .spent
                .checked_add(amount)
                .ok_or(PermissionError::ExceedsTotalLimit)?;
            if new_spent > record.limit_total {
                return Err(PermissionError::ExceedsTotalLimit);
            }
            record.spent = new_spent;
        }
        let remaining = recurring_quota::remaining(env, &record);
        let new_spend_ledger = env.ledger().sequence();

        // Capture the parent link before writing the updated record so we can
        // walk the chain without holding an immutable borrow.
        let mut next_parent = match (record.parent_owner.clone(), record.parent_delegate.clone()) {
            (Some(p_owner), Some(p_delegate)) => Some((p_owner, p_delegate)),
            _ => None,
        };
        env.storage().persistent().set(&key, &record);
        extend_persistent_ttl_if_needed(env, &key);

        Self::record_spend_stats(env, owner, delegate, amount);

        // Record the current ledger sequence and timestamp for velocity tracking.
        env.storage().persistent().set(
            &DataKey::LastSpendLedger(owner.clone(), delegate.clone()),
            &new_spend_ledger,
        );
        env.storage().persistent().set(
            &DataKey::LastSpendTimestamp(owner.clone(), delegate.clone()),
            &env.ledger().timestamp(),
        );

        // #368: Accrue this spend into the pair's rolling-window accumulator.
        Self::record_rolling_window_spend(env, owner, delegate, amount)?;

        // Walk the parent chain, deducting the same amount from each ancestor's
        // allowance so a child's spend is also reflected against the allowance
        // it was carved out of (issue #332). This path is now shared between
        // execute_spend and execute_spend_via_relayer (issue #55).
        while let Some((p_owner, p_delegate)) = next_parent {
            let parent_key = DataKey::Permission(p_owner, p_delegate);
            let mut parent_record: PermissionRecord =
                env.storage().persistent().get(&parent_key).unwrap();

            if !recurring_quota::consume(env, &mut parent_record, amount)? {
                // #846: ancestors use the same legacy epoch reset as the leaf
                // so a parent's window rolls over consistently.
                Self::reset_legacy_epoch(env, &mut parent_record);
                let parent_spent = parent_record
                    .spent
                    .checked_add(amount)
                    .ok_or(PermissionError::ExceedsTotalLimit)?;
                if parent_spent > parent_record.limit_total {
                    return Err(PermissionError::ExceedsTotalLimit);
                }
                parent_record.spent = parent_spent;
            }
            next_parent = match (
                parent_record.parent_owner.clone(),
                parent_record.parent_delegate.clone(),
            ) {
                (Some(pp_owner), Some(pp_delegate)) => Some((pp_owner, pp_delegate)),
                _ => None,
            };
            env.storage().persistent().set(&parent_key, &parent_record);
            extend_persistent_ttl_if_needed(env, &parent_key);
        }

        Ok(SpendExecutionResult {
            remaining_allowance: remaining,
            new_spend_ledger,
        })
    }

    /// Rejects a spend when the configured velocity limit has not yet elapsed
    /// since the last recorded spend for this (owner, delegate) pair (issues
    /// #54, #290). Called from both `execute_spend` and
    /// `execute_spend_via_relayer` before the new spend is recorded, so direct
    /// and relayed spends share the same throttle.
    ///
    /// The primary check is against `env.ledger().sequence()`, which is
    /// deterministic and immune to validator clock drift: a spend is rejected
    /// while `current_ledger < last_spend_ledger + min_interval_ledgers`. When
    /// a wall-clock floor (`MinSpendIntervalSecs`) is also configured, the
    /// spend must additionally satisfy
    /// `now >= last_spend_timestamp + min_interval_secs`. The timestamp check
    /// can only tighten the limiter, never loosen it, so drift cannot be used
    /// to bypass the ledger interval. No-op when no interval is configured or
    /// no prior spend exists.
    fn check_velocity(
        env: &Env,
        owner: &Address,
        delegate: &Address,
    ) -> Result<(), PermissionError> {
        let min_interval_ledgers: u32 = env
            .storage()
            .instance()
            .get(&DataKey::MinSpendInterval)
            .unwrap_or(0);
        if min_interval_ledgers > 0 {
            if let Some(last_ledger) = env
                .storage()
                .persistent()
                .get::<DataKey, u32>(&DataKey::LastSpendLedger(owner.clone(), delegate.clone()))
            {
                // Saturate so a last_ledger near u32::MAX keeps the pair
                // throttled instead of wrapping around and unlocking it.
                let next_allowed = last_ledger.saturating_add(min_interval_ledgers);
                if env.ledger().sequence() < next_allowed {
                    return Err(PermissionError::VelocityLimitExceeded);
                }
            }
        }

        let min_interval_secs: u64 = env
            .storage()
            .instance()
            .get(&DataKey::MinSpendIntervalSecs)
            .unwrap_or(0);
        if min_interval_secs > 0 {
            // Pairs whose last spend predates timestamp tracking have no
            // recorded timestamp; they are governed by the ledger check alone.
            if let Some(last_ts) =
                env.storage()
                    .persistent()
                    .get::<DataKey, u64>(&DataKey::LastSpendTimestamp(
                        owner.clone(),
                        delegate.clone(),
                    ))
            {
                let next_allowed = last_ts.saturating_add(min_interval_secs);
                if env.ledger().timestamp() < next_allowed {
                    return Err(PermissionError::VelocityLimitExceeded);
                }
            }
        }

        Ok(())
    }

    /// Load the instance-level rolling-window configuration, if any.
    fn rolling_window_config(env: &Env) -> Option<RollingWindowLimit> {
        env.storage().instance().get(&DataKey::RollingWindowConfig)
    }

    /// Load (and lazily roll over) the rolling-window state for a pair.
    ///
    /// A window that has fully elapsed is reset to start at the current ledger
    /// with an accumulator of zero, so the cap applies to a true sliding window
    /// rather than a fixed bucket (issue #368).
    fn load_rolling_window_state(
        env: &Env,
        owner: &Address,
        delegate: &Address,
    ) -> RollingWindowLimit {
        let config = Self::rolling_window_config(env).unwrap_or(RollingWindowLimit {
            window_ledgers: 0,
            max_spend_in_window: 0,
            current_window_spend: 0,
            window_start_ledger: 0,
        });
        let current_ledger = env.ledger().sequence();
        let mut state: RollingWindowLimit = env
            .storage()
            .persistent()
            .get(&DataKey::RollingWindowState(
                owner.clone(),
                delegate.clone(),
            ))
            .unwrap_or(RollingWindowLimit {
                window_ledgers: config.window_ledgers,
                max_spend_in_window: config.max_spend_in_window,
                current_window_spend: 0,
                window_start_ledger: current_ledger,
            });
        state.window_ledgers = config.window_ledgers;
        state.max_spend_in_window = config.max_spend_in_window;
        if state.window_ledgers > 0
            && current_ledger
                >= state
                    .window_start_ledger
                    .saturating_add(state.window_ledgers)
        {
            state.current_window_spend = 0;
            state.window_start_ledger = current_ledger;
        }
        state
    }

    /// Reject a spend that would push the pair's cumulative spend within the
    /// current rolling window past `max_spend_in_window` (issue #368).
    ///
    /// No-op when the cap is disabled (`max_spend_in_window == 0`) or the
    /// window length is zero. Called before any state mutation so a rejected
    /// spend leaves the accumulator untouched.
    fn check_rolling_window(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        amount: i128,
    ) -> Result<(), PermissionError> {
        let config = match Self::rolling_window_config(env) {
            Some(config) if config.window_ledgers > 0 && config.max_spend_in_window > 0 => config,
            _ => return Ok(()),
        };
        if amount <= 0 {
            return Ok(());
        }
        let state = Self::load_rolling_window_state(env, owner, delegate);
        let projected = state
            .current_window_spend
            .checked_add(amount)
            .ok_or(PermissionError::VelocityLimitExceeded)?;
        if projected > config.max_spend_in_window {
            return Err(PermissionError::VelocityLimitExceeded);
        }
        Ok(())
    }

    /// Accrue a successful spend into the pair's rolling-window accumulator,
    /// rolling the window over first if it has elapsed (issue #368).
    fn record_rolling_window_spend(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        amount: i128,
    ) -> Result<(), PermissionError> {
        if Self::rolling_window_config(env).is_none() {
            return Ok(());
        }
        let mut state = Self::load_rolling_window_state(env, owner, delegate);
        if state.window_ledgers == 0 {
            return Ok(());
        }
        state.current_window_spend = state
            .current_window_spend
            .checked_add(amount)
            .ok_or(PermissionError::VelocityLimitExceeded)?;
        env.storage().persistent().set(
            &DataKey::RollingWindowState(owner.clone(), delegate.clone()),
            &state,
        );
        Ok(())
    }

    /// Register (or rotate) the ed25519 public key used to verify this
    /// delegate's signed messages in `execute_spend_via_relayer`. Must be
    /// called by the delegate directly (a real, gas-paying transaction) —
    /// after this one-time setup, subsequent spends can be relayed gaslessly.
    pub fn set_relayer_key(
        env: Env,
        delegate: Address,
        public_key: BytesN<32>,
    ) -> Result<(), PermissionError> {
        delegate.require_auth();

        let old_key: Option<BytesN<32>> = env
            .storage()
            .instance()
            .get(&DataKey::RelayerKey(delegate.clone()));

        env.storage()
            .instance()
            .set(&DataKey::RelayerKey(delegate.clone()), &public_key);
        bump_instance_ttl(&env);

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("relaykey"),
                delegate.clone(),
            ),
            RelayerKeyChangedEvent {
                delegate: delegate.clone(),
                old_key,
                new_key: public_key,
            },
        );

        // Relayer keys aren't scoped to an (owner, delegate) pair, so the
        // audit trail is keyed by (delegate, delegate) rather than a real
        // owner relationship.
        Self::append_audit_log(
            &env,
            &delegate,
            &delegate,
            delegate.clone(),
            symbol_short!("relaykey"),
        );

        Ok(())
    }

    /// Returns the delegate's registered relayer signing key, if any.
    pub fn get_relayer_key(env: Env, delegate: Address) -> Option<BytesN<32>> {
        env.storage().instance().get(&DataKey::RelayerKey(delegate))
    }

    /// Returns the next nonce a relayed spend for this (owner, delegate) pair
    /// must use.
    pub fn get_relayer_nonce(env: Env, owner: Address, delegate: Address) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::RelayerNonce(owner, delegate))
            .unwrap_or(0)
    }

    /// Returns the next nonce a channel-based relayed spend for this
    /// (owner, delegate, channel_id) triple must use (issue #367).
    /// Channels are independent lanes (0..=255), enabling parallel spends.
    pub fn get_channel_nonce(env: Env, owner: Address, delegate: Address, channel_id: u32) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::ChannelNonce(owner, delegate, channel_id))
            .unwrap_or(0)
    }

    /// Returns the current execution epoch for relayed spends.
    pub fn get_execution_epoch(env: Env, owner: Address, delegate: Address) -> EpochConfig {
        env.storage()
            .persistent()
            .get(&DataKey::ExecutionEpoch(owner, delegate))
            .unwrap_or(EpochConfig {
                current_epoch: 0,
                epoch_started_ledger: 0,
            })
    }

    /// Invalidates a stalled relayer nonce (and every nonce below it) for the
    /// `(owner, delegate)` pair so later signed spends are no longer blocked
    /// behind a dropped or censored submission (issue #297).
    ///
    /// Must be authorized by the owner. `nonce` must be at least the current
    /// expected nonce; the expected nonce is advanced to `nonce + 1`, so any
    /// outstanding signed message carrying a cancelled nonce is rejected with
    /// [`PermissionError::InvalidNonce`]. The delegation itself is untouched.
    ///
    /// # Errors
    /// - [`PermissionError::PermissionNotFound`] if no permission exists.
    /// - [`PermissionError::NonceAlreadyUsed`] if `nonce` was already consumed
    ///   or cancelled, or if advancing past it would overflow.
    pub fn cancel_nonce(
        env: Env,
        owner: Address,
        delegate: Address,
        nonce: u64,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        if !env
            .storage()
            .persistent()
            .has(&DataKey::Permission(owner.clone(), delegate.clone()))
        {
            return Err(PermissionError::PermissionNotFound);
        }

        let nonce_key = DataKey::RelayerNonce(owner.clone(), delegate.clone());
        let expected_nonce: u64 = env.storage().persistent().get(&nonce_key).unwrap_or(0);
        if nonce < expected_nonce {
            return Err(PermissionError::NonceAlreadyUsed);
        }
        let next_nonce = nonce
            .checked_add(1)
            .ok_or(PermissionError::NonceAlreadyUsed)?;

        env.storage().persistent().set(&nonce_key, &next_nonce);
        extend_persistent_ttl_if_needed(&env, &nonce_key);

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("nonce_cxl"),
                delegate.clone(),
            ),
            NonceCancelledEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                cancelled_nonce: nonce,
                next_nonce,
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &delegate,
            owner.clone(),
            symbol_short!("nonce_cxl"),
        );

        Ok(())
    }

    /// Bulk-invalidate all relayer nonces up to and including `up_to_nonce`
    /// for an `(owner, delegate)` pair whose agent private key is suspected
    /// of being compromised (issue #335).
    ///
    /// Must be authorized by the owner. The stored expected nonce is advanced
    /// to `up_to_nonce + 1`, so every signed message carrying any nonce
    /// ≤ `up_to_nonce` is permanently rejected with
    /// [`PermissionError::InvalidNonce`]. The delegation itself is untouched —
    /// the owner can continue granting fresh relayer nonces for new spends.
    ///
    /// This is the batch companion to [`Self::cancel_nonce`]: `cancel_nonce`
    /// targets a single stalled nonce, while `invalidate_nonce_range` is
    /// designed for the key-compromise recovery path where potentially many
    /// signed messages need to be voided in one call.
    ///
    /// # Errors
    /// - [`PermissionError::PermissionNotFound`] if no permission exists for
    ///   `(owner, delegate)`.
    /// - [`PermissionError::NonceAlreadyUsed`] if `up_to_nonce` is already
    ///   below the current expected nonce (all those nonces are already
    ///   consumed/cancelled), or if advancing past `up_to_nonce` would
    ///   overflow the nonce counter.
    pub fn invalidate_nonce_range(
        env: Env,
        owner: Address,
        delegate: Address,
        up_to_nonce: u64,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        if !env
            .storage()
            .persistent()
            .has(&DataKey::Permission(owner.clone(), delegate.clone()))
        {
            return Err(PermissionError::PermissionNotFound);
        }

        let nonce_key = DataKey::RelayerNonce(owner.clone(), delegate.clone());
        let current_nonce: u64 = env.storage().persistent().get(&nonce_key).unwrap_or(0);

        // Reject if up_to_nonce is already below what's expected — all nonces
        // in that range have already been consumed or cancelled.
        if up_to_nonce < current_nonce {
            return Err(PermissionError::NonceAlreadyUsed);
        }

        let next_nonce = up_to_nonce
            .checked_add(1)
            .ok_or(PermissionError::NonceAlreadyUsed)?;

        env.storage().persistent().set(&nonce_key, &next_nonce);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("nonce_inv")),
            NonceBatchInvalidatedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                up_to_nonce,
                next_nonce,
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &delegate,
            owner.clone(),
            symbol_short!("nonce_inv"),
        );

        Ok(())
    }

    /// Execute a spend on the delegate's behalf from a relayer, without
    /// requiring the delegate to submit (or pay fees for) the transaction
    /// themselves.
    ///
    /// The delegate authorizes the spend by signing a [`RelayedSpendMessage`]
    /// off-chain with the key registered via `set_relayer_key`; any relayer
    /// can then submit that message and signature here. The signature is
    /// verified with Soroban's ed25519 crypto primitive against the
    /// delegate's registered public key, the `nonce` and `epoch` must match
    /// the current execution context (preventing replay), and
    /// `expiration_ledger` must not yet have been reached.
    ///
    /// The signed payload names no contract entrypoint, so this path is only
    /// usable by unscoped delegations: for a permission carrying a
    /// [`ScopedPermissionConfig`] (issue #369) the shared validation rejects
    /// the relayed spend with [`PermissionError::UnauthorizedFunction`],
    /// because there is no way for the signature to attest *which* function
    /// the relayer is invoking on the delegate's behalf. Relayed agents on a
    /// scoped grant must therefore submit [`Self::execute_spend_scoped`]
    /// themselves. Scoping fails closed here rather than being skipped.
    // Reason: Soroban ABI entry point — signature is part of the published
    // on-chain ABI and cannot be restructured without a breaking change.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_spend_via_relayer(
        env: Env,
        relayer: Address,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
        nonce: u64,
        expiration_ledger: u32,
        epoch: u32,
        signature: BytesN<64>,
    ) -> Result<(), PermissionError> {
        Self::apply_relayed_spend(
            &env,
            &relayer,
            &owner,
            &delegate,
            amount,
            &merchant,
            nonce,
            expiration_ledger,
            epoch,
            &signature,
        )
    }

    /// Execute a spend on the delegate's behalf from a relayer and reimburse
    /// the relayer's gas fee from a sponsor's pre-funded sponsorship budget
    /// (issue #755).
    ///
    /// Validation, signature verification, nonce handling and spend application
    /// are identical to [`Self::execute_spend_via_relayer`]. Only once the spend
    /// has succeeded is [`sponsorship::charge_fee`] invoked, which deducts
    /// `fee_stroops` from `sponsor`'s budget and transfers the reimbursement to
    /// `relayer` through [`sponsorship::deduct_and_reimburse_relayer`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::execute_spend_via_relayer`], plus the
    /// sponsorship errors raised by [`sponsorship::charge_fee`]:
    /// [`PermissionError::NotFound`] when `sponsor` has no policy,
    /// [`PermissionError::PermissionPaused`] when that policy is inactive,
    /// [`PermissionError::Unauthorized`] when `relayer` is not the policy's
    /// relayer, [`PermissionError::ExceedsPerTxLimit`] when `fee_stroops`
    /// exceeds the per-transaction cap, and
    /// [`PermissionError::ExceedsTotalLimit`] when the budget or the sponsored
    /// transaction count is exhausted. A failed spend never reaches the
    /// sponsorship deduction, so its budget is left untouched.
    // Reason: Soroban ABI entry point — signature is part of the published
    // on-chain ABI and cannot be restructured without a breaking change.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_sponsored_relayed_spend(
        env: Env,
        relayer: Address,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
        sponsored: SponsoredRelayedSpend,
    ) -> Result<(), PermissionError> {
        Self::apply_relayed_spend(
            &env,
            &relayer,
            &owner,
            &delegate,
            amount,
            &merchant,
            sponsored.nonce,
            sponsored.expiration_ledger,
            sponsored.epoch,
            &sponsored.signature,
        )?;

        // The spend has been applied successfully — charge the sponsor and pay
        // the relayer. Any error here reverts the whole invocation, including
        // the spend, so sponsorship charging stays atomic with execution.
        sponsorship::charge_fee(&env, &sponsored.sponsor, &relayer, sponsored.fee_stroops)?;

        Ok(())
    }

    /// Shared implementation behind the relayer spend entrypoints.
    ///
    /// Verifies `relayer`'s authorization and signature, validates the spend
    /// against the delegation policy and applies it. Callers are contract
    /// entrypoints; state is only mutated once every check has passed.
    // Reason: internal helper mirroring its entrypoint's ABI-level arguments.
    #[allow(clippy::too_many_arguments)]
    fn apply_relayed_spend(
        env: &Env,
        relayer: &Address,
        owner: &Address,
        delegate: &Address,
        amount: i128,
        merchant: &Address,
        nonce: u64,
        expiration_ledger: u32,
        epoch: u32,
        signature: &BytesN<64>,
    ) -> Result<(), PermissionError> {
        relayer.require_auth();

        // Emergency freeze check: block all spends from frozen relayer addresses.
        if Self::is_relayer_frozen(env.clone(), relayer.clone()) {
            return Err(PermissionError::RelayerFrozen);
        }

        Self::reject_ephemeral_relayer_spend(env, owner, delegate)?;

        if env.ledger().sequence() >= expiration_ledger {
            return Err(PermissionError::SignatureExpired);
        }

        let epoch_config = Self::get_execution_epoch(env.clone(), owner.clone(), delegate.clone());
        if epoch != epoch_config.current_epoch {
            return Err(PermissionError::StaleEpoch);
        }

        let nonce_key = DataKey::RelayerNonce(owner.clone(), delegate.clone());
        let expected_nonce: u64 = env.storage().persistent().get(&nonce_key).unwrap_or(0);
        if nonce != expected_nonce {
            return Err(PermissionError::InvalidNonce);
        }

        let public_key: BytesN<32> = env
            .storage()
            .instance()
            .get(&DataKey::RelayerKey(delegate.clone()))
            .ok_or(PermissionError::RelayerKeyNotSet)?;

        let message = RelayedSpendMessage {
            owner: owner.clone(),
            delegate: delegate.clone(),
            merchant: merchant.clone(),
            amount,
            nonce,
            expiration_ledger,
            epoch,
        };
        // #690: verify over the versioned, domain-separated payload rather
        // than the bare message XDR, so a signature is bound to this exact
        // contract deployment and semver and cannot be replayed across
        // deployments or after an upgrade.
        let signing_payload = relayed_spend_signing_payload(env, &message);
        env.crypto()
            .ed25519_verify(&public_key, &signing_payload, signature);

        // Signature verified — apply the same validation rules as a direct
        // execute_spend before mutating state.
        Self::can_spend(
            env.clone(),
            owner.clone(),
            delegate.clone(),
            amount,
            merchant.clone(),
        )?;

        // #54: Velocity check — reject if min_spend_interval has not yet elapsed
        // since the last recorded spend ledger for this (owner, delegate) pair.
        // Shared with execute_spend so direct and relayed spends share the
        // same throttle (issue #179).
        // Velocity check for relayed spend path
        Self::check_velocity(env, owner, delegate)?;

        // #368: Rolling-window cap, shared with the direct spend path.
        Self::check_rolling_window(env, owner, delegate, amount)?;

        // Advance the nonce before mutating spend state so a replay attempt
        // within the same ledger is rejected even if apply_spend panics.
        let next_nonce = nonce.checked_add(1).ok_or(PermissionError::InvalidNonce)?;
        env.storage().persistent().set(&nonce_key, &next_nonce);

        // apply_spend increments the child record, walks the full parent chain,
        // updates usage stats, and records the last spend ledger — identical to
        // the direct execute_spend path (issue #55).
        let result = Self::apply_spend(env, owner, delegate, amount)?;

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("relayed"),
                delegate.clone(),
            ),
            PermissionSpendEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                merchant: merchant.clone(),
                amount,
                remaining: result.remaining_allowance,
            },
        );

        Ok(())
    }

    /// Execute a spend on the delegate's behalf from a relayer, using a
    /// specific channel nonce lane (issue #367).
    ///
    /// This is the multi-channel analogue of [`Self::execute_spend_via_relayer`].
    /// The delegate authorizes the spend by signing a
    /// [`ChannelRelayedSpendMessage`] off-chain with the key registered via
    /// `set_relayer_key`; any relayer can then submit that message and
    /// signature here. The signature is verified against the delegate's
    /// registered public key. The `channel_id` (0..=255) selects an independent
    /// nonce lane, so concurrent spends on different channels never block each
    /// other. The `nonce` must match the current expected nonce for that
    /// channel, and `expiration_ledger` must not yet have been reached.
    ///
    /// The signed payload names no contract entrypoint, so this path is only
    /// usable by unscoped delegations: for a permission carrying a
    /// [`ScopedPermissionConfig`] (issue #369) the shared validation rejects
    /// the relayed spend with [`PermissionError::UnauthorizedFunction`],
    /// because there is no way for the signature to attest *which* function
    /// the relayer is invoking on the delegate's behalf. Relayed agents on a
    /// scoped grant must therefore submit [`Self::execute_spend_scoped`]
    /// themselves. Scoping fails closed here rather than being skipped.
    // Reason: Soroban ABI entry point — signature is part of the published
    // on-chain ABI and cannot be restructured without a breaking change.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_spend_via_channel(
        env: Env,
        relayer: Address,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
        channel_sig: ChannelSpendSignature,
        expiration_ledger: u32,
        epoch: u32,
    ) -> Result<(), PermissionError> {
        relayer.require_auth();

        // Emergency freeze check: block all spends from frozen relayer addresses.
        if Self::is_relayer_frozen(env.clone(), relayer.clone()) {
            return Err(PermissionError::RelayerFrozen);
        }

        Self::reject_ephemeral_relayer_spend(&env, &owner, &delegate)?;

        if env.ledger().sequence() >= expiration_ledger {
            return Err(PermissionError::SignatureExpired);
        }

        let epoch_config = Self::get_execution_epoch(env.clone(), owner.clone(), delegate.clone());
        if epoch != epoch_config.current_epoch {
            return Err(PermissionError::StaleEpoch);
        }

        // Validate channel_id range (0..=255)
        if channel_sig.channel_id > 255 {
            return Err(PermissionError::InvalidParam);
        }

        let nonce_key =
            DataKey::ChannelNonce(owner.clone(), delegate.clone(), channel_sig.channel_id);
        let expected_nonce: u64 = env.storage().persistent().get(&nonce_key).unwrap_or(0);
        if channel_sig.nonce != expected_nonce {
            return Err(PermissionError::InvalidNonce);
        }

        let public_key: BytesN<32> = env
            .storage()
            .instance()
            .get(&DataKey::RelayerKey(delegate.clone()))
            .ok_or(PermissionError::RelayerKeyNotSet)?;

        let message = ChannelRelayedSpendMessage {
            owner: owner.clone(),
            delegate: delegate.clone(),
            merchant: merchant.clone(),
            amount,
            channel_id: channel_sig.channel_id,
            nonce: channel_sig.nonce,
            expiration_ledger,
            epoch,
        };
        // #848: verify over the versioned, domain-separated payload, never
        // the bare message XDR.
        let message_bytes = channel_spend_signing_payload(&env, &message);
        env.crypto()
            .ed25519_verify(&public_key, &message_bytes, &channel_sig.signature);

        // Signature verified — apply the same validation rules as a direct
        // execute_spend before mutating state.
        Self::can_spend(
            env.clone(),
            owner.clone(),
            delegate.clone(),
            amount,
            merchant.clone(),
        )?;

        // #54: Velocity check — reject if min_spend_interval has not yet elapsed
        // since the last recorded spend ledger for this (owner, delegate) pair.
        // Shared with execute_spend so direct and relayed spends share the
        // same throttle (issue #179).
        Self::check_velocity(&env, &owner, &delegate)?;

        // #368: Rolling-window cap, shared with the direct spend path.
        Self::check_rolling_window(&env, &owner, &delegate, amount)?;

        // Advance the nonce before mutating spend state so a replay attempt
        // within the same ledger is rejected even if apply_spend panics.
        let next_nonce = channel_sig
            .nonce
            .checked_add(1)
            .ok_or(PermissionError::InvalidNonce)?;
        env.storage().persistent().set(&nonce_key, &next_nonce);
        extend_persistent_ttl_if_needed(&env, &nonce_key);

        let active_channels_key = DataKey::ActiveChannels(owner.clone(), delegate.clone());
        let mut active_channels: Vec<u32> = env
            .storage()
            .persistent()
            .get(&active_channels_key)
            .unwrap_or_else(|| Vec::new(&env));
        if !active_channels.contains(channel_sig.channel_id) {
            active_channels.push_back(channel_sig.channel_id);
            env.storage()
                .persistent()
                .set(&active_channels_key, &active_channels);
            extend_persistent_ttl_if_needed(&env, &active_channels_key);
        }

        // apply_spend increments the child record, walks the full parent chain,
        // updates usage stats, and records the last spend ledger — identical to
        // the direct execute_spend path (issue #55).
        let result = Self::apply_spend(&env, &owner, &delegate, amount)?;

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("chn_spnd"),
                delegate.clone(),
            ),
            PermissionSpendEvent {
                owner,
                delegate,
                merchant,
                amount,
                remaining: result.remaining_allowance,
            },
        );

        Ok(())
    }

    /// Grant a delegation jointly controlled by multiple owners (issue #326).
    ///
    /// `owners` must be non-empty and contain no duplicates. `threshold` is
    /// the minimum number of owner signatures required to authorize a spend
    /// (1 <= threshold <= owners.len()). The caller must be one of `owners`.
    /// Stored keyed by `(owners[0], delegate)`.
    // Reason: Soroban ABI entry point — signature is part of the published
    // on-chain ABI and cannot be restructured without a breaking change.
    #[allow(clippy::too_many_arguments)]
    pub fn grant_multi_owner(
        env: Env,
        caller: Address,
        owners: Vec<Address>,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
        threshold: u32,
    ) -> Result<(), PermissionError> {
        if ttl_ledgers == 0 {
            return Err(PermissionError::InvalidTtl);
        }

        caller.require_auth();

        if owners.is_empty() || !owners.contains(&caller) {
            return Err(PermissionError::Unauthorized);
        }
        if threshold == 0 || threshold > owners.len() {
            return Err(PermissionError::InvalidParam);
        }

        // Reject self-delegation unless explicitly allowed, mirroring the
        // guard already applied on `grant` and `grant_child`.
        let allow_self: bool = env
            .storage()
            .instance()
            .get(&DataKey::AllowSelfDelegation)
            .unwrap_or(false);
        if !allow_self && owners.contains(&delegate) {
            return Err(PermissionError::SelfDelegationNotAllowed);
        }
        if limit_per_tx <= 0 || limit_total < limit_per_tx {
            return Err(PermissionError::InvalidParam);
        }

        // Validate merchant whitelist bounds and uniqueness.
        Self::validate_merchant_list(&env, &allowed_merchants)?;

        let mut unique_owners: Vec<Address> = Vec::new(&env);
        for owner in owners.iter() {
            if unique_owners.contains(&owner) {
                return Err(PermissionError::InvalidParam);
            }
            unique_owners.push_back(owner);
        }

        let primary_owner = unique_owners.get(0).unwrap();
        let expires_at_ledger = Self::grant_expiry_ledger(&env, ttl_ledgers)?;

        let record = MultiOwnerPermission {
            owners: unique_owners.clone(),
            threshold,
            delegate: delegate.clone(),
            limit_total,
            spent: 0,
            limit_per_tx,
            allowed_merchants,
            status: PermissionStatus::Active,
            expires_at_ledger,
            created_at: env.ledger().timestamp(),
        };

        env.storage().persistent().set(
            &DataKey::MultiPermission(primary_owner.clone(), delegate.clone()),
            &record,
        );
        extend_persistent_ttl_if_needed(
            &env,
            &DataKey::MultiPermission(primary_owner.clone(), delegate.clone()),
        );

        // Index the grant by delegate so a queued spend can resolve the one
        // grant — and therefore the one quorum — it draws on (issue #377).
        Self::add_to_address_index(
            &env,
            &DataKey::DelegateMultiGrants(delegate.clone()),
            &primary_owner,
        );

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("mgrant")),
            MultiOwnerGrantedEvent {
                primary_owner,
                delegate,
                owner_count: unique_owners.len(),
                threshold,
                total_limit: limit_total,
            },
        );

        Ok(())
    }

    /// Dry-run validation of a multi-owner spend, identical to `can_spend`
    /// but requiring `threshold`-of-`owners` valid signers instead of a
    /// single delegate-authorized owner (issue #326). Returns
    /// [`PermissionError::InvalidParam`] when `amount` is not positive.
    pub fn can_spend_multi(
        env: Env,
        primary_owner: Address,
        delegate: Address,
        signers: Vec<Address>,
        amount: i128,
        merchant: Address,
    ) -> Result<(), PermissionError> {
        if amount <= 0 {
            return Err(PermissionError::InvalidParam);
        }

        let key = DataKey::MultiPermission(primary_owner, delegate);
        let record: MultiOwnerPermission = match env.storage().persistent().get(&key) {
            Some(r) => r,
            None => return Err(PermissionError::PermissionNotFound),
        };

        match record.status {
            PermissionStatus::Active => {}
            PermissionStatus::Paused => return Err(PermissionError::PermissionPaused),
            PermissionStatus::Expired => return Err(PermissionError::Expired),
            PermissionStatus::Revoked => return Err(PermissionError::Unauthorized),
        }

        if env.ledger().sequence() >= record.expires_at_ledger {
            return Err(PermissionError::Expired);
        }

        let mut counted: Vec<Address> = Vec::new(&env);
        let mut valid_signers: u32 = 0;
        for signer in signers.iter() {
            if record.owners.contains(&signer) && !counted.contains(&signer) {
                counted.push_back(signer);
                valid_signers += 1;
            }
        }
        if valid_signers < record.threshold {
            return Err(PermissionError::InsufficientSignatures);
        }

        if amount > record.limit_per_tx {
            return Err(PermissionError::ExceedsPerTxLimit);
        }

        let remaining = record.limit_total - record.spent;
        if amount > remaining {
            return Err(PermissionError::ExceedsTotalLimit);
        }

        if !record.allowed_merchants.is_empty() {
            let mut allowed = false;
            for m in record.allowed_merchants.iter() {
                if m == merchant {
                    allowed = true;
                    break;
                }
            }
            if !allowed {
                return Err(PermissionError::MerchantNotAllowed);
            }
        }

        Ok(())
    }

    /// Execute a multi-owner delegated spend. Requires the delegate's
    /// authorization plus authorization from each address in `signers`; at
    /// least `threshold` of `signers` must be registered owners (issue #326).
    /// Returns [`PermissionError::InvalidParam`] when `amount` is not positive.
    pub fn execute_spend_multi(
        env: Env,
        primary_owner: Address,
        delegate: Address,
        signers: Vec<Address>,
        amount: i128,
        merchant: Address,
    ) -> Result<(), PermissionError> {
        if amount <= 0 {
            return Err(PermissionError::InvalidParam);
        }

        delegate.require_auth();

        // Deduplicate signers before requiring auth or counting them toward
        // quorum: a duplicate-padded list must not waste auth frames, and
        // must not be able to satisfy the threshold with fewer real
        // signers than intended.
        let mut unique_signers: Vec<Address> = Vec::new(&env);
        for signer in signers.iter() {
            if !unique_signers.contains(&signer) {
                unique_signers.push_back(signer);
            }
        }
        for signer in unique_signers.iter() {
            signer.require_auth();
        }

        Self::can_spend_multi(
            env.clone(),
            primary_owner.clone(),
            delegate.clone(),
            unique_signers.clone(),
            amount,
            merchant.clone(),
        )?;

        // #368: Rolling-window cap applies to multi-owner spends too.
        Self::check_rolling_window(&env, &primary_owner, &delegate, amount)?;

        let key = DataKey::MultiPermission(primary_owner.clone(), delegate.clone());
        let mut record: MultiOwnerPermission = env.storage().persistent().get(&key).unwrap();

        record.spent = record
            .spent
            .checked_add(amount)
            .filter(|spent| *spent <= record.limit_total)
            .ok_or(PermissionError::ExceedsAllowance)?;
        env.storage().persistent().set(&key, &record);
        extend_persistent_ttl_if_needed(&env, &key);

        Self::record_rolling_window_spend(&env, &primary_owner, &delegate, amount)?;

        let remaining = record.limit_total - record.spent;

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("mspent")),
            MultiOwnerSpendEvent {
                primary_owner,
                delegate,
                merchant,
                amount,
                remaining,
                signer_count: unique_signers.len(),
            },
        );

        Ok(())
    }

    /// Queues `amount` for `recipient` against the delegate's multi-owner
    /// (quorum) grant and returns the new proposal id (issue #377).
    ///
    /// Enterprise co-signers cannot always sign at the same moment, so the
    /// spend is parked for `SPEND_PROPOSAL_TTL_LEDGERS` (~24 hours) and settled
    /// automatically by `approve_spend_proposal` once `threshold` owners have
    /// co-signed. The delegate authenticates here but contributes no approval:
    /// self-delegation is refused by `grant_multi_owner`, so the delegate is
    /// never one of the grant's owners.
    ///
    /// The grant must authorize the spend exactly as a synchronous multi-owner
    /// spend would — the whitelist is enforced against `recipient`, which is
    /// the spend's merchant — and the same rolling-window cap is applied as a
    /// pre-flight so a proposal that could not settle now is rejected early.
    ///
    /// # Errors
    /// - [`PermissionError::InvalidParam`] when `amount` is not positive.
    /// - [`PermissionError::NoMultiOwnerGrant`] when the delegate holds no
    ///   multi-owner grant.
    /// - [`PermissionError::AmbiguousMultiOwnerGrant`] when the delegate holds
    ///   more than one multi-owner grant, so the quorum to apply is unclear.
    /// - [`PermissionError::PermissionNotFound`], `PermissionPaused`,
    ///   `Expired`, `ExceedsPerTxLimit`, `ExceedsTotalLimit` or
    ///   `MerchantNotAllowed` when the grant would not authorize this spend.
    /// - [`PermissionError::VelocityLimitExceeded`] when the rolling-window cap
    ///   would already be exceeded.
    /// - [`PermissionError::TooManyPendingProposals`] when the delegate already
    ///   has `MAX_PENDING_SPEND_PROPOSALS` live queued spends.
    pub fn propose_spend(
        env: Env,
        delegate: Address,
        recipient: Address,
        amount: i128,
    ) -> Result<u64, PermissionError> {
        delegate.require_auth();
        if amount <= 0 {
            return Err(PermissionError::InvalidParam);
        }

        let grant = Self::resolve_multi_owner_grant(&env, &delegate)?;
        let primary_owner = grant.owners.get(0).unwrap();
        Self::check_multi_owner_spend(&env, &grant, amount, &recipient)?;
        Self::check_rolling_window(&env, &primary_owner, &delegate, amount)?;

        // Drop whatever is no longer co-signable before counting, so an
        // expired or settled proposal never consumes a slot.
        let mut queued = Self::reap_spend_proposals(&env, &delegate);
        if queued.len() >= MAX_PENDING_SPEND_PROPOSALS {
            return Err(PermissionError::TooManyPendingProposals);
        }

        let proposal_id = env
            .storage()
            .instance()
            .get(&DataKey::SpendProposalCounter)
            .unwrap_or(0u64)
            .checked_add(1)
            .ok_or(PermissionError::InvalidParam)?;
        let proposal = PendingSpendProposal {
            proposal_id,
            recipient: recipient.clone(),
            amount,
            approvals: Vec::new(&env),
            expires_at_ledger: compute_expiry_ledger(
                env.ledger().sequence(),
                SPEND_PROPOSAL_TTL_LEDGERS,
            )?,
            is_executed: false,
            primary_owner: primary_owner.clone(),
            delegate: delegate.clone(),
            threshold: grant.threshold,
            proposed_at: env.ledger().timestamp(),
        };

        env.storage()
            .persistent()
            .set(&DataKey::SpendProposal(proposal_id), &proposal);
        extend_persistent_ttl_if_needed(&env, &DataKey::SpendProposal(proposal_id));
        queued.push_back(proposal_id);
        env.storage()
            .persistent()
            .set(&DataKey::DelegateSpendProposals(delegate.clone()), &queued);
        extend_persistent_ttl_if_needed(&env, &DataKey::DelegateSpendProposals(delegate.clone()));
        env.storage()
            .instance()
            .set(&DataKey::SpendProposalCounter, &proposal_id);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("sprop"), proposal_id),
            SpendProposedEvent {
                proposal_id,
                delegate,
                primary_owner,
                recipient,
                amount,
                threshold: grant.threshold,
                expires_at_ledger: proposal.expires_at_ledger,
            },
        );

        Ok(proposal_id)
    }

    /// Records `owner`'s co-signature on a queued spend and settles it as soon
    /// as the grant's quorum is reached (issue #377).
    ///
    /// `owner` must be one of the grant's registered owners and must
    /// authenticate this invocation. The SDK exposes no invoker to read the
    /// signer from, so — like every other entry point in this contract — the
    /// co-signer is passed explicitly and its authorization is required here.
    /// A duplicate signature is rejected rather than counted twice, so
    /// re-submitting one owner can never make up a quorum.
    ///
    /// The spend settles inside the approval that reaches `threshold`: the
    /// grant's allowance is debited and [`MultiOwnerSpendEvent`] is emitted. A
    /// proposal can sit in the queue for a full day, so the grant is
    /// re-validated against its *current* state first — a spend queued before
    /// the grant was paused, revoked, expired, whitelisted differently, or
    /// partly drained by other spends cannot settle through it.
    ///
    /// # Errors
    /// - [`PermissionError::ProposalNotFound`] for an unknown `proposal_id`.
    /// - [`PermissionError::ProposalAlreadyExecuted`] once it has settled.
    /// - [`PermissionError::ProposalExpired`] once the 24-hour window closed.
    /// - [`PermissionError::PermissionNotFound`] if the backing grant is gone.
    /// - [`PermissionError::Unauthorized`] if `owner` is not a grant owner.
    /// - [`PermissionError::ProposalAlreadyApproved`] on a second signature.
    /// - the grant policy errors listed on `propose_spend` when the queued spend
    ///   no longer fits the grant, in which case no approval is recorded.
    pub fn approve_spend_proposal(
        env: Env,
        proposal_id: u64,
        owner: Address,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        let proposal_key = DataKey::SpendProposal(proposal_id);
        let mut proposal: PendingSpendProposal = env
            .storage()
            .persistent()
            .get(&proposal_key)
            .ok_or(PermissionError::ProposalNotFound)?;
        if proposal.is_executed {
            return Err(PermissionError::ProposalAlreadyExecuted);
        }
        if env.ledger().sequence() >= proposal.expires_at_ledger {
            return Err(PermissionError::ProposalExpired);
        }

        let grant_key =
            DataKey::MultiPermission(proposal.primary_owner.clone(), proposal.delegate.clone());
        let grant: MultiOwnerPermission = env
            .storage()
            .persistent()
            .get(&grant_key)
            .ok_or(PermissionError::PermissionNotFound)?;
        if !grant.owners.contains(&owner) {
            return Err(PermissionError::Unauthorized);
        }
        if proposal.approvals.contains(&owner) {
            return Err(PermissionError::ProposalAlreadyApproved);
        }

        // Validate before recording anything: an approval that cannot settle
        // must not be stored, or the queue would accumulate signatures on a
        // spend that can never execute.
        Self::check_multi_owner_spend(&env, &grant, proposal.amount, &proposal.recipient)?;
        Self::check_rolling_window(
            &env,
            &proposal.primary_owner,
            &proposal.delegate,
            proposal.amount,
        )?;

        // #849: a quorum migration may have removed approving owners or
        // raised the threshold since this proposal was queued. Only approvals
        // from owners still in the live `grant.owners` count, and they are
        // measured against the live `grant.threshold`, not the snapshot.
        let mut live_approvals: Vec<Address> = Vec::new(&env);
        for approver in proposal.approvals.iter() {
            if grant.owners.contains(&approver) {
                live_approvals.push_back(approver);
            }
        }
        live_approvals.push_back(owner.clone());
        proposal.approvals = live_approvals;
        proposal.threshold = grant.threshold;
        let approval_count = proposal.approvals.len();
        let reached_quorum = approval_count >= grant.threshold;

        if reached_quorum {
            Self::settle_spend_proposal(&env, &grant_key, &mut proposal)?;
        }
        env.storage().persistent().set(&proposal_key, &proposal);
        extend_persistent_ttl_if_needed(&env, &proposal_key);
        extend_persistent_ttl_if_needed(&env, &grant_key);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("sappr"), proposal_id),
            SpendProposalApprovedEvent {
                proposal_id,
                approver: owner,
                approval_count,
                threshold: proposal.threshold,
                executed: reached_quorum,
            },
        );

        Ok(())
    }

    /// Withdraws a queued spend before it reaches quorum (issue #377).
    ///
    /// Callable by the delegate that queued it, or by any of the grant's
    /// registered owners so a co-signer can drop a proposal the delegate queued
    /// in error. The record is deleted rather than flagged, so a cancelled
    /// spend can never be co-signed afterwards and its storage is released. A
    /// settled proposal cannot be cancelled.
    ///
    /// # Errors
    /// - [`PermissionError::ProposalNotFound`] for an unknown `proposal_id` —
    ///   including one already cancelled.
    /// - [`PermissionError::ProposalAlreadyExecuted`] once it has settled.
    /// - [`PermissionError::PermissionNotFound`] if the backing grant is gone.
    /// - [`PermissionError::Unauthorized`] if `caller` is neither the delegate
    ///   nor a grant owner.
    pub fn cancel_spend_proposal(
        env: Env,
        proposal_id: u64,
        caller: Address,
    ) -> Result<(), PermissionError> {
        caller.require_auth();

        let proposal_key = DataKey::SpendProposal(proposal_id);
        let proposal: PendingSpendProposal = env
            .storage()
            .persistent()
            .get(&proposal_key)
            .ok_or(PermissionError::ProposalNotFound)?;
        if proposal.is_executed {
            return Err(PermissionError::ProposalAlreadyExecuted);
        }

        if caller != proposal.delegate {
            let grant: MultiOwnerPermission = env
                .storage()
                .persistent()
                .get(&DataKey::MultiPermission(
                    proposal.primary_owner.clone(),
                    proposal.delegate.clone(),
                ))
                .ok_or(PermissionError::PermissionNotFound)?;
            if !grant.owners.contains(&caller) {
                return Err(PermissionError::Unauthorized);
            }
        }

        env.storage().persistent().remove(&proposal_key);
        Self::deindex_spend_proposal(&env, &proposal.delegate, proposal_id);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("spcncl"), proposal_id),
            SpendProposalCancelledEvent {
                proposal_id,
                cancelled_by: caller,
            },
        );

        Ok(())
    }

    /// Read-only getter for one queued spend proposal.
    ///
    /// Settled proposals stay queryable for audit; cancelled ones are deleted
    /// and read back as [`PermissionError::ProposalNotFound`].
    pub fn get_spend_proposal(
        env: Env,
        proposal_id: u64,
    ) -> Result<PendingSpendProposal, PermissionError> {
        env.storage()
            .persistent()
            .get(&DataKey::SpendProposal(proposal_id))
            .ok_or(PermissionError::ProposalNotFound)
    }

    /// Read-only getter listing the spends `delegate` currently has queued for
    /// co-signing, oldest first. Settled and expired proposals are skipped, so
    /// the queue only ever reports spends that can still be approved.
    pub fn get_spend_proposals(
        env: Env,
        delegate: Address,
    ) -> soroban_sdk::Vec<PendingSpendProposal> {
        let mut proposals = soroban_sdk::Vec::new(&env);
        for id in Self::live_spend_proposal_ids(&env, &delegate).iter() {
            if let Some(proposal) = env.storage().persistent().get(&DataKey::SpendProposal(id)) {
                proposals.push_back(proposal);
            }
        }
        proposals
    }

    /// Resolves the single multi-owner grant a queued spend draws on.
    ///
    /// A proposal inherits the grant's co-signing roster, owner set and
    /// threshold, so it is only unambiguous when the delegate holds exactly
    /// one multi-owner grant. Several grants are refused rather than guessed
    /// at: settling against the wrong one would apply a quorum the delegate
    /// never agreed to.
    fn resolve_multi_owner_grant(
        env: &Env,
        delegate: &Address,
    ) -> Result<MultiOwnerPermission, PermissionError> {
        let primary_owners: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::DelegateMultiGrants(delegate.clone()))
            .unwrap_or_else(|| Vec::new(env));

        let mut grant: Option<MultiOwnerPermission> = None;
        for primary_owner in primary_owners.iter() {
            let key = DataKey::MultiPermission(primary_owner, delegate.clone());
            if let Some(record) = env
                .storage()
                .persistent()
                .get::<DataKey, MultiOwnerPermission>(&key)
            {
                if grant.is_some() {
                    return Err(PermissionError::AmbiguousMultiOwnerGrant);
                }
                grant = Some(record);
            }
        }

        grant.ok_or(PermissionError::NoMultiOwnerGrant)
    }

    /// Validates a queued spend against the grant's live state: the grant must
    /// be active and unexpired, and the spend must fit the per-transaction and
    /// total limits and target an approved merchant.
    ///
    /// Mirrors the policy half of `can_spend_multi`; the signature count is
    /// deliberately excluded because the queue accumulates it over time, and
    /// every call re-reads the grant so a day-old proposal is checked against
    /// today's limits.
    fn check_multi_owner_spend(
        env: &Env,
        grant: &MultiOwnerPermission,
        amount: i128,
        merchant: &Address,
    ) -> Result<(), PermissionError> {
        if amount <= 0 {
            return Err(PermissionError::InvalidParam);
        }

        match grant.status {
            PermissionStatus::Active => {}
            PermissionStatus::Paused => return Err(PermissionError::PermissionPaused),
            PermissionStatus::Expired => return Err(PermissionError::Expired),
            PermissionStatus::Revoked => return Err(PermissionError::Unauthorized),
        }
        if env.ledger().sequence() >= grant.expires_at_ledger {
            return Err(PermissionError::Expired);
        }
        if amount > grant.limit_per_tx {
            return Err(PermissionError::ExceedsPerTxLimit);
        }
        if amount > grant.limit_total - grant.spent {
            return Err(PermissionError::ExceedsTotalLimit);
        }
        if !grant.allowed_merchants.is_empty() && !grant.allowed_merchants.contains(merchant) {
            return Err(PermissionError::MerchantNotAllowed);
        }
        Ok(())
    }

    /// Debits a settled queued spend from its grant's allowance and marks the
    /// proposal executed.
    ///
    /// Called only from the approval that reaches quorum, after
    /// `check_multi_owner_spend` has re-validated the grant, and emits the same
    /// `MultiOwnerSpendEvent` as a synchronous multi-owner spend so indexers
    /// need no separate path for queued spends.
    fn settle_spend_proposal(
        env: &Env,
        grant_key: &DataKey,
        proposal: &mut PendingSpendProposal,
    ) -> Result<(), PermissionError> {
        let mut grant: MultiOwnerPermission = env
            .storage()
            .persistent()
            .get(grant_key)
            .ok_or(PermissionError::PermissionNotFound)?;
        grant.spent = grant
            .spent
            .checked_add(proposal.amount)
            .filter(|spent| *spent <= grant.limit_total)
            .ok_or(PermissionError::ExceedsAllowance)?;
        env.storage().persistent().set(grant_key, &grant);

        Self::record_rolling_window_spend(
            env,
            &proposal.primary_owner,
            &proposal.delegate,
            proposal.amount,
        )?;

        proposal.is_executed = true;

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("mspent")),
            MultiOwnerSpendEvent {
                primary_owner: proposal.primary_owner.clone(),
                delegate: proposal.delegate.clone(),
                merchant: proposal.recipient.clone(),
                amount: proposal.amount,
                remaining: grant.limit_total - grant.spent,
                signer_count: proposal.approvals.len(),
            },
        );

        Ok(())
    }

    /// Ids of `delegate`'s queued proposals that are neither settled nor past
    /// their expiry, in queue order.
    fn live_spend_proposal_ids(env: &Env, delegate: &Address) -> soroban_sdk::Vec<u64> {
        let queued: soroban_sdk::Vec<u64> = env
            .storage()
            .persistent()
            .get(&DataKey::DelegateSpendProposals(delegate.clone()))
            .unwrap_or_else(|| Vec::new(env));

        let now = env.ledger().sequence();
        let mut live = Vec::new(env);
        for id in queued.iter() {
            let is_co_signable = env
                .storage()
                .persistent()
                .get::<DataKey, PendingSpendProposal>(&DataKey::SpendProposal(id))
                .map(|proposal| !proposal.is_executed && now < proposal.expires_at_ledger)
                .unwrap_or(false);
            if is_co_signable {
                live.push_back(id);
            }
        }
        live
    }

    /// Drops the index entries that can no longer be co-signed and returns the
    /// live id list.
    ///
    /// Settled proposals keep their record so they stay auditable, but an
    /// expired one can never settle, so its record and rent are released. Both
    /// stop counting against `MAX_PENDING_SPEND_PROPOSALS`.
    fn reap_spend_proposals(env: &Env, delegate: &Address) -> soroban_sdk::Vec<u64> {
        let index_key = DataKey::DelegateSpendProposals(delegate.clone());
        let queued: soroban_sdk::Vec<u64> = env
            .storage()
            .persistent()
            .get(&index_key)
            .unwrap_or_else(|| Vec::new(env));

        let now = env.ledger().sequence();
        let mut live = Vec::new(env);
        for id in queued.iter() {
            let proposal_key = DataKey::SpendProposal(id);
            match env
                .storage()
                .persistent()
                .get::<DataKey, PendingSpendProposal>(&proposal_key)
            {
                Some(proposal) if !proposal.is_executed && now < proposal.expires_at_ledger => {
                    live.push_back(id);
                }
                Some(proposal) => {
                    if !proposal.is_executed {
                        env.storage().persistent().remove(&proposal_key);
                    }
                }
                None => {}
            }
        }
        env.storage().persistent().set(&index_key, &live);

        live
    }

    /// Removes `proposal_id` from `delegate`'s queue index.
    fn deindex_spend_proposal(env: &Env, delegate: &Address, proposal_id: u64) {
        let index_key = DataKey::DelegateSpendProposals(delegate.clone());
        let mut queued: soroban_sdk::Vec<u64> = env
            .storage()
            .persistent()
            .get(&index_key)
            .unwrap_or_else(|| Vec::new(env));
        if let Some(index) = queued.first_index_of(&proposal_id) {
            queued.remove(index);
            env.storage().persistent().set(&index_key, &queued);
        }
    }

    /// Read-only getter for a multi-owner permission record.
    pub fn get_multi_permission(
        env: Env,
        primary_owner: Address,
        delegate: Address,
    ) -> Result<MultiOwnerPermission, PermissionError> {
        env.storage()
            .persistent()
            .get(&DataKey::MultiPermission(primary_owner, delegate))
            .ok_or(PermissionError::PermissionNotFound)
    }

    /// Reconfigure an existing multi-owner permission's owner set and quorum
    /// threshold in place (issue #371).
    ///
    /// An enterprise that needs to widen a grant from 2-of-3 to 3-of-5 used to
    /// have to revoke and re-grant, which reset the historical `spent`
    /// allowance and stranded every live spend nonce. This entry point mutates
    /// only the quorum fields of the existing record, so `limit_total`,
    /// `spent`, `limit_per_tx`, `allowed_merchants`, `status`,
    /// `expires_at_ledger` and `created_at` all carry over. The nonce and epoch
    /// sequences (`RelayerNonce`, `ChannelNonce`, `ExecutionEpoch`) and the
    /// rolling-window state live under separate `(primary_owner, delegate)`
    /// keys and are never touched here, so replay protection and velocity
    /// accounting also survive.
    ///
    /// Authorization is checked against the **existing** quorum before anything
    /// is written, so a migration can never be authorized under a weaker
    /// threshold than the one already in force. Each distinct current owner
    /// listed in `proposal.signers` must produce a `require_auth` frame, and at
    /// least `record.threshold` of them must be present. Signers that are not
    /// current owners carry no weight and are ignored; duplicates are collapsed
    /// so a duplicate-padded list cannot manufacture quorum out of one owner.
    ///
    /// `proposal.new_owners[0]` must stay `proposal.primary_owner`. The
    /// record is stored under that key, as is every nonce, epoch and
    /// rolling-window entry for the pair, so promoting a different owner to
    /// first position would strand all of it.
    ///
    /// No delegate authorization is required: the delegate is the governed
    /// party, not a participant in its own quorum, and letting it veto
    /// governance would leave a cooperative spester able to block a rotation
    /// the owners have already approved.
    ///
    /// # Errors
    /// - [`PermissionError::PermissionNotFound`] if no multi-owner permission
    ///   exists for `(primary_owner, delegate)`.
    /// - [`PermissionError::Unauthorized`] if the record has been revoked.
    /// - [`PermissionError::InvalidParam`] if `new_owners` is empty, repeats an
    ///   owner, does not start with `primary_owner`, or `new_threshold` falls
    ///   outside `1..=new_owners.len()`.
    /// - [`PermissionError::SelfDelegationNotAllowed`] if the new owner set
    ///   admits the delegate while self-delegation is disabled.
    /// - [`PermissionError::InsufficientSignatures`] if fewer than the current
    ///   threshold of distinct current owners endorse the proposal.
    pub fn migrate_quorum_threshold(
        env: Env,
        proposal: UpdateQuorumThresholdProposal,
    ) -> Result<(), PermissionError> {
        let primary_owner = proposal.primary_owner.clone();
        let delegate = proposal.delegate.clone();
        let key = DataKey::MultiPermission(primary_owner.clone(), delegate.clone());

        let mut record: MultiOwnerPermission = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;

        if record.status == PermissionStatus::Revoked {
            return Err(PermissionError::Unauthorized);
        }

        // ── Validate the replacement quorum ──────────────────────────────
        if proposal.new_owners.is_empty()
            || proposal.new_threshold == 0
            || proposal.new_threshold > proposal.new_owners.len()
        {
            return Err(PermissionError::InvalidParam);
        }

        let mut unique_new_owners: Vec<Address> = Vec::new(&env);
        for owner in proposal.new_owners.iter() {
            if unique_new_owners.contains(&owner) {
                return Err(PermissionError::InvalidParam);
            }
            unique_new_owners.push_back(owner);
        }

        // The record and all of its derived state hang off `owners[0]`, so the
        // primary owner has to stay put; only the tail of the set may change.
        match unique_new_owners.get(0) {
            Some(first) if first == primary_owner => {}
            _ => return Err(PermissionError::InvalidParam),
        }

        // Mirror the self-delegation guard from `grant_multi_owner`: a
        // migration must not be a back door around it.
        let allow_self: bool = env
            .storage()
            .instance()
            .get(&DataKey::AllowSelfDelegation)
            .unwrap_or(false);
        if !allow_self && unique_new_owners.contains(&delegate) {
            return Err(PermissionError::SelfDelegationNotAllowed);
        }

        // ── Verify the quorum already in force ───────────────────────────
        let mut endorsers: Vec<Address> = Vec::new(&env);
        for signer in proposal.signers.iter() {
            if record.owners.contains(&signer) && !endorsers.contains(&signer) {
                endorsers.push_back(signer);
            }
        }
        if endorsers.len() < record.threshold {
            return Err(PermissionError::InsufficientSignatures);
        }
        for endorser in endorsers.iter() {
            endorser.require_auth();
        }

        // ── Apply: quorum fields only ────────────────────────────────────
        // Everything else on `record` — above all `spent` and `limit_total` —
        // is deliberately left as-is so the migration cannot be used to
        // launder a drained allowance back to full.
        let old_threshold = record.threshold;
        let old_owner_count = record.owners.len();
        record.threshold = proposal.new_threshold;
        record.owners = unique_new_owners;
        env.storage().persistent().set(&key, &record);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("mqmig")),
            QuorumThresholdMigratedEvent {
                primary_owner,
                delegate,
                old_threshold,
                new_threshold: record.threshold,
                old_owner_count,
                new_owner_count: record.owners.len(),
                endorser_count: endorsers.len(),
            },
        );

        Ok(())
    }

    /// Dry-run a spend and report whether it would succeed, without mutating state.
    ///
    /// Reuses the identical validation sequence from `can_spend`.  Because this
    /// function never writes to storage it is safe to call at any time without
    /// requiring delegate auth — the caller supplies no secret; they only learn
    /// whether a *particular amount / merchant* would pass.
    ///
    /// # Returns
    /// A [`SpendPreview`] with:
    /// - `allowed = true` when every rule passes.
    /// - `reason` — a short [`Symbol`] code:
    ///   `"ok"`, `"not_found"`, `"expired"`, `"paused"`,
    ///   `"unauthorized"`, `"per_tx_limit"`, `"total_limit"`, `"bad_merchant"`.
    /// - `remaining_after` — how much allowance would be left *after* the
    ///   spend if it were executed; when `allowed = false` this equals the
    ///   current remaining (i.e. the spend is not subtracted).
    pub fn preview_spend(
        env: Env,
        owner: Address,
        delegate: Address,
        amount: i128,
        merchant: Address,
    ) -> SpendPreview {
        // Compute current remaining before we know whether the call will pass.
        let current_remaining: i128 = env
            .storage()
            .persistent()
            .get::<DataKey, PermissionRecord>(&DataKey::Permission(owner.clone(), delegate.clone()))
            .map(|r| recurring_quota::remaining(&env, &r))
            .unwrap_or(0);

        match Self::can_spend(env.clone(), owner, delegate, amount, merchant) {
            Ok(()) => SpendPreview {
                allowed: true,
                reason: Symbol::new(&env, "ok"),
                remaining_after: current_remaining - amount,
            },
            Err(e) => {
                let reason = match e {
                    PermissionError::PermissionNotFound => Symbol::new(&env, "not_found"),
                    PermissionError::Expired => Symbol::new(&env, "expired"),
                    PermissionError::PermissionPaused => Symbol::new(&env, "paused"),
                    PermissionError::Unauthorized => Symbol::new(&env, "unauthorized"),
                    PermissionError::ExceedsPerTxLimit => Symbol::new(&env, "per_tx_limit"),
                    PermissionError::ExceedsTotalLimit => Symbol::new(&env, "total_limit"),
                    PermissionError::MerchantNotAllowed => Symbol::new(&env, "bad_merchant"),
                    PermissionError::OutsideAuthorizedWindow => Symbol::new(&env, "outside_win"),
                    PermissionError::UnauthorizedFunction => Symbol::new(&env, "bad_function"),
                    // Remaining variants cannot be returned by can_spend but
                    // exhaustively handled to satisfy the compiler.
                    _ => Symbol::new(&env, "unauthorized"),
                };
                SpendPreview {
                    allowed: false,
                    reason,
                    remaining_after: current_remaining,
                }
            }
        }
    }

    pub fn get_permissions_by_owner(env: Env, owner: Address) -> Vec<PermissionRecord> {
        let delegates: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::UserPermissions(owner.clone()))
            .unwrap_or(Vec::new(&env));

        let mut records = Vec::new(&env);
        for delegate in delegates.iter() {
            if let Some(record) = env
                .storage()
                .persistent()
                .get(&DataKey::Permission(owner.clone(), delegate))
            {
                records.push_back(record);
            }
        }
        records
    }

    /// Returns stored permissions granted to `delegate` by every indexed owner.
    pub fn get_permissions_by_delegate(env: Env, delegate: Address) -> Vec<PermissionRecord> {
        let owners: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::DelegatePermissions(delegate.clone()))
            .unwrap_or_else(|| Vec::new(&env));

        let mut records = Vec::new(&env);
        for owner in owners.iter() {
            if let Some(record) = env
                .storage()
                .persistent()
                .get(&DataKey::Permission(owner, delegate.clone()))
            {
                records.push_back(record);
            }
        }
        records
    }

    /// Resets the owner's SAC allowance for `delegate` on `token` to zero once
    /// the delegation has expired, so a lapsed delegation cannot keep pulling
    /// funds through a stale `approve`.
    ///
    /// Open to any caller at zero cost: there is no caller parameter and no
    /// reward, and the call only ever lowers an allowance. Expiry uses the
    /// effective (lineage-capped) expiry, so a child is sweepable once any
    /// ancestor has lapsed. A zero allowance is a no-op with no event.
    ///
    /// Note: the SAC's `approve` itself calls `owner.require_auth()`, so the
    /// submitting transaction must carry an owner auth entry for this
    /// invocation (e.g. a pre-signed sweep handed to a keeper).
    ///
    /// # Errors
    /// - [`PermissionError::PermissionNotFound`] if no delegation exists.
    /// - [`PermissionError::DelegationNotExpired`] if it is still live.
    pub fn sweep_expired_allowance(
        env: Env,
        owner: Address,
        delegate: Address,
        token: Address,
    ) -> Result<(), PermissionError> {
        let record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&DataKey::Permission(owner.clone(), delegate.clone()))
            .ok_or(PermissionError::PermissionNotFound)?;

        let current_ledger = env.ledger().sequence();
        if current_ledger < Self::effective_expiry(&env, &record) {
            return Err(PermissionError::DelegationNotExpired);
        }

        let token_client = soroban_sdk::token::Client::new(&env, &token);
        let reclaimed_amount = token_client.allowance(&owner, &delegate);
        if reclaimed_amount == 0 {
            return Ok(());
        }
        token_client.approve(&owner, &delegate, &0, &current_ledger);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("allow_rcl")),
            AllowanceReclaimedEvent {
                owner,
                delegate,
                token,
                reclaimed_amount,
            },
        );
        Ok(())
    }

    /// Read-only getter for a single-owner permission record.
    ///
    /// Returns `PermissionError::PermissionNotFound` when no permission has
    /// been granted for the `(owner, delegate)` pair.
    pub fn get_permission(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Result<PermissionRecord, PermissionError> {
        let key = DataKey::Permission(owner, delegate);
        env.storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)
    }

    /// Remaining allowance for a `(owner, delegate)` pair, i.e.
    /// `limit_total - spent` on the single-owner permission record.
    pub fn get_remaining_allowance(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Result<i128, PermissionError> {
        let key = DataKey::Permission(owner, delegate);
        let record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;
        Ok(recurring_quota::remaining(&env, &record))
    }

    /// Typed allowance getter: returns limit, spent, remaining (clamped ≥ 0),
    /// and expiry. Returns PermissionError::PermissionNotFound for unknown pairs (issue #98).
    pub fn get_allowance_detail(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Result<RemainingAllowance, PermissionError> {
        let key = DataKey::Permission(owner, delegate);
        let record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;

        let raw = recurring_quota::remaining(&env, &record);
        let remaining = if raw < 0 { 0 } else { raw };

        Ok(RemainingAllowance {
            limit: record.limit_total,
            spent: recurring_quota::epoch_spent(&env, &record),
            remaining,
            expires_at_ledger: record.expires_at_ledger,
        })
    }

    /// Increase the total allowance for an existing permission grant.
    ///
    /// Emits [`AllowanceIncreasedEvent`] only when `amount > 0` and the limit
    /// actually rises. A zero `amount` is a no-op: storage is untouched and no
    /// event is published.
    pub fn increase_allowance(
        env: Env,
        owner: Address,
        delegate: Address,
        amount: i128,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        if amount == 0 {
            return Ok(());
        }
        if amount < 0 {
            return Err(PermissionError::InvalidParam);
        }

        let perm_key = DataKey::Permission(owner.clone(), delegate.clone());
        let mut record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&perm_key)
            .ok_or(PermissionError::PermissionNotFound)?;

        let old_limit = record.limit_total;
        let new_limit = old_limit
            .checked_add(amount)
            .ok_or(PermissionError::InvalidParam)?;

        record.limit_total = new_limit;
        env.storage().persistent().set(&perm_key, &record);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("allowinc")),
            AllowanceIncreasedEvent {
                owner,
                delegate,
                old_limit,
                new_limit,
            },
        );

        Ok(())
    }

    pub fn decrease_allowance(
        env: Env,
        owner: Address,
        delegate: Address,
        amount: i128,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        if amount <= 0 {
            return Err(PermissionError::InvalidParam);
        }

        let perm_key = DataKey::Permission(owner.clone(), delegate.clone());
        let record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&perm_key)
            .ok_or(PermissionError::PermissionNotFound)?;

        if record.status == PermissionStatus::Revoked {
            return Err(PermissionError::Unauthorized);
        }
        if env.ledger().sequence() >= record.expires_at_ledger {
            return Err(PermissionError::Expired);
        }

        let pend_key = DataKey::PendingDecrement(owner.clone(), delegate.clone());
        if env.storage().persistent().has(&pend_key) {
            return Err(PermissionError::PendingDecreaseExists);
        }

        if record.limit_total - amount < record.spent {
            return Err(PermissionError::LimitBelowSpent);
        }

        let timelock = Self::get_decrease_timelock_secs(env.clone());
        let execution_time = env
            .ledger()
            .timestamp()
            .checked_add(timelock)
            .ok_or(PermissionError::InvalidExpiry)?;

        let pending = PendingAllowanceDecrement {
            amount,
            execution_time,
        };

        env.storage().persistent().set(&pend_key, &pending);
        extend_persistent_ttl_if_needed(&env, &pend_key);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("allowdecq")),
            AllowanceDecreaseQueuedEvent {
                owner,
                delegate,
                amount,
                execution_time,
            },
        );

        Ok(())
    }

    /// Cancel a pending allowance decrease queued for `(owner, delegate)`.
    /// Only `owner` may cancel a pending decrease.
    pub fn cancel_pending_decrease(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Result<(), PermissionError> {
        owner.require_auth();
        let pend_key = DataKey::PendingDecrement(owner, delegate);
        if !env.storage().persistent().has(&pend_key) {
            return Err(PermissionError::NotFound);
        }
        env.storage().persistent().remove(&pend_key);
        Ok(())
    }

    pub fn execute_decrease_allowance(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Result<(), PermissionError> {
        owner.require_auth();

        let pend_key = DataKey::PendingDecrement(owner.clone(), delegate.clone());
        let pending: PendingAllowanceDecrement = env
            .storage()
            .persistent()
            .get(&pend_key)
            .ok_or(PermissionError::NotFound)?;

        if pending.amount <= 0 {
            return Err(PermissionError::InvalidParam);
        }

        if env.ledger().timestamp() < pending.execution_time {
            return Err(PermissionError::TimeLockActive);
        }

        let perm_key = DataKey::Permission(owner.clone(), delegate.clone());
        let mut record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&perm_key)
            .ok_or(PermissionError::PermissionNotFound)?;

        let previous_limit = record.limit_total;
        let new_limit = record
            .limit_total
            .checked_sub(pending.amount)
            .ok_or(PermissionError::InvalidParam)?;
        if new_limit < record.spent {
            return Err(PermissionError::LimitBelowSpent);
        }

        record.limit_total = new_limit;
        env.storage().persistent().set(&perm_key, &record);
        extend_persistent_ttl_if_needed(&env, &perm_key);
        env.storage().persistent().remove(&pend_key);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("allowdec")),
            AllowanceDecreasedEvent {
                owner,
                delegate,
                old_limit: previous_limit,
                new_limit,
            },
        );

        Ok(())
    }

    fn bump_execution_epoch(
        env: &Env,
        owner: &Address,
        delegate: &Address,
    ) -> Result<(), PermissionError> {
        let current = Self::get_execution_epoch(env.clone(), owner.clone(), delegate.clone());
        let next_epoch = current
            .current_epoch
            .checked_add(1)
            .ok_or(PermissionError::InvalidParam)?;
        let updated = EpochConfig {
            current_epoch: next_epoch,
            epoch_started_ledger: env.ledger().sequence(),
        };
        env.storage().persistent().set(
            &DataKey::ExecutionEpoch(owner.clone(), delegate.clone()),
            &updated,
        );
        Ok(())
    }

    pub fn pause(env: Env, owner: Address, delegate: Address) -> Result<(), PermissionError> {
        owner.require_auth();

        let perm_key = DataKey::Permission(owner.clone(), delegate.clone());
        let mut record: PermissionRecord = match env.storage().persistent().get(&perm_key) {
            Some(r) => r,
            None => return Err(PermissionError::PermissionNotFound),
        };

        if record.status != PermissionStatus::Active {
            return Err(PermissionError::AlreadyPaused);
        }

        Self::bump_execution_epoch(&env, &owner, &delegate)?;
        record.status = PermissionStatus::Paused;
        env.storage().persistent().set(&perm_key, &record);
        extend_persistent_ttl_if_needed(&env, &perm_key);

        let reason_code = symbol_short!("none");
        env.storage().persistent().set(
            &DataKey::PauseMetadata(owner.clone(), delegate.clone()),
            &PauseMetadata {
                paused_by: owner.clone(),
                reason_code: reason_code.clone(),
                paused_at_ledger: env.ledger().sequence(),
            },
        );

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("paused")),
            PermissionPausedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                paused_by: owner.clone(),
                reason_code,
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &delegate,
            owner.clone(),
            symbol_short!("paused"),
        );

        Ok(())
    }

    pub fn resume(env: Env, owner: Address, delegate: Address) -> Result<(), PermissionError> {
        owner.require_auth();

        let perm_key = DataKey::Permission(owner.clone(), delegate.clone());
        let mut record: PermissionRecord = match env.storage().persistent().get(&perm_key) {
            Some(r) => r,
            None => return Err(PermissionError::PermissionNotFound),
        };

        // #847: only a Paused, unexpired permission may be resumed. Revoked
        // and Expired records are terminal and must never be resurrected.
        match record.status {
            PermissionStatus::Paused => {}
            PermissionStatus::Active => return Err(PermissionError::AlreadyActive),
            PermissionStatus::Revoked => return Err(PermissionError::Unauthorized),
            PermissionStatus::Expired => return Err(PermissionError::Expired),
        }
        if env.ledger().sequence() >= Self::effective_expiry(&env, &record) {
            return Err(PermissionError::Expired);
        }

        Self::bump_execution_epoch(&env, &owner, &delegate)?;
        record.status = PermissionStatus::Active;
        env.storage().persistent().set(&perm_key, &record);
        extend_persistent_ttl_if_needed(&env, &perm_key);
        env.storage()
            .persistent()
            .remove(&DataKey::PauseMetadata(owner.clone(), delegate.clone()));

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("resumed")),
            PermissionResumedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
                resumed_by: owner.clone(),
            },
        );

        Self::append_audit_log(
            &env,
            &owner,
            &delegate,
            owner.clone(),
            symbol_short!("resumed"),
        );

        Ok(())
    }

    /// Returns the stored pause metadata for `(owner, delegate)`.
    ///
    /// # Errors
    /// [`PermissionError::PermissionNotFound`] if no pause metadata is stored
    /// for the pair.
    pub fn get_pause_metadata(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Result<PauseMetadata, PermissionError> {
        env.storage()
            .persistent()
            .get(&DataKey::PauseMetadata(owner, delegate))
            .ok_or(PermissionError::PermissionNotFound)
    }

    pub fn set_admin(env: Env, admin: Address) {
        admin.require_auth();
        if env.storage().instance().has(&DataKey::Admin) {
            panic!("Admin already set");
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        bump_instance_ttl(&env);
    }

    /// Returns the current contract admin, if initialized.
    pub fn get_admin(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::Admin)
    }

    /// Returns the currently proposed pending admin, if any.
    pub fn get_pending_admin(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::PendingAdmin)
    }

    /// Returns whether self-delegation (`owner == delegate`) is globally allowed.
    pub fn get_allow_self_delegation(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::AllowSelfDelegation)
            .unwrap_or(false)
    }

    /// Propose a new admin as part of a two-step admin transfer.
    /// Only the current admin can propose. Stores the proposed address
    /// until `accept_admin` is called by that address.
    pub fn propose_admin(
        env: Env,
        caller: Address,
        new_admin: Address,
    ) -> Result<(), PermissionError> {
        caller.require_auth();
        let stored_admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(PermissionError::NotFound)?;
        if caller != stored_admin {
            return Err(PermissionError::Unauthorized);
        }
        if new_admin == stored_admin {
            return Err(PermissionError::InvalidParam);
        }
        env.storage()
            .instance()
            .set(&DataKey::PendingAdmin, &new_admin);
        bump_instance_ttl(&env);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("adm_prop")),
            AdminProposedEvent {
                current_admin: caller,
                new_admin,
            },
        );

        Ok(())
    }

    /// Accept a previously proposed admin role.
    /// Only the address stored by `propose_admin` may call this.
    pub fn accept_admin(env: Env, caller: Address) -> Result<(), PermissionError> {
        caller.require_auth();
        let pending: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingAdmin)
            .ok_or(PermissionError::NotFound)?;
        if caller != pending {
            return Err(PermissionError::Unauthorized);
        }
        let previous_admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(PermissionError::NotFound)?;
        env.storage().instance().set(&DataKey::Admin, &caller);
        env.storage().instance().remove(&DataKey::PendingAdmin);
        bump_instance_ttl(&env);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("adm_acc")),
            AdminAcceptedEvent {
                previous_admin,
                new_admin: caller,
            },
        );

        Ok(())
    }

    /// Immediately suspend all delegated spend entry points for `relayer`.
    ///
    /// Once frozen, any call to [`Self::execute_spend_via_relayer`],
    /// [`Self::execute_spend_via_channel`], or [`Self::execute_spend_multi`]
    /// that names `relayer` as the submitting relayer will fail with
    /// [`PermissionError::RelayerFrozen`] until the entry is manually removed
    /// from storage.
    ///
    /// Only the contract admin may call this.
    ///
    /// Returns `true` when the relayer was newly frozen (idempotent: returns
    /// `true` even if it was already frozen, so callers can confirm the freeze
    /// without a separate query).
    pub fn freeze_relayer(
        env: Env,
        admin: Address,
        relayer: Address,
    ) -> Result<bool, PermissionError> {
        Self::require_admin(&env, &admin)?;

        env.storage()
            .instance()
            .set(&DataKey::FrozenRelayer(relayer.clone()), &true);
        bump_instance_ttl(&env);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("rlyr_frz")),
            RelayerFrozenEvent { admin, relayer },
        );

        Ok(true)
    }

    /// Lifts the freeze on a previously frozen relayer, resuming all
    /// delegated spend entry points that were blocked.
    ///
    /// Only the contract admin may call this.
    ///
    /// Returns `true` when the relayer was unfrozen (idempotent: returns
    /// `true` even if it was already unfrozen).
    pub fn unfreeze_relayer(
        env: Env,
        admin: Address,
        relayer: Address,
    ) -> Result<bool, PermissionError> {
        Self::require_admin(&env, &admin)?;

        env.storage()
            .instance()
            .remove(&DataKey::FrozenRelayer(relayer.clone()));
        bump_instance_ttl(&env);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("rlyrunfrz")),
            RelayerFrozenEvent { admin, relayer },
        );

        Ok(true)
    }

    /// Returns `true` when `relayer` has been frozen by an admin.
    ///
    /// This is a pure read that costs no write resources; use it from off-chain
    /// tooling or as a pre-flight check before submitting a relayed spend.
    pub fn is_relayer_frozen(env: Env, relayer: Address) -> bool {
        env.storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::FrozenRelayer(relayer))
            .unwrap_or(false)
    }

    // ── Gas sponsorship (issue #689) ────────────────────────────────────────

    /// Create or replace the gas sponsorship policy funded by `sponsor`.
    ///
    /// Only `relayer` may draw reimbursements, each capped at
    /// `max_fee_per_tx_stroops`, for at most `remaining_tx_count` transactions.
    /// The budget is held in `fee_token` (normally the native XLM SAC). The
    /// fee token cannot be switched while a non-zero balance remains.
    pub fn configure_sponsorship(
        env: Env,
        sponsor: Address,
        relayer: Address,
        fee_token: Address,
        max_fee_per_tx_stroops: i128,
        remaining_tx_count: u32,
    ) -> Result<(), PermissionError> {
        sponsor.require_auth();
        sponsorship::configure(
            &env,
            &sponsor,
            &relayer,
            &fee_token,
            max_fee_per_tx_stroops,
            remaining_tx_count,
        )
    }

    /// Deposit `amount` of the policy's fee token from `sponsor` into the
    /// sponsorship budget. Returns the new budget balance.
    pub fn fund_sponsorship(
        env: Env,
        sponsor: Address,
        amount: i128,
    ) -> Result<i128, PermissionError> {
        sponsor.require_auth();
        sponsorship::fund(&env, &sponsor, amount)
    }

    /// Reimburse `relayer` `fee_stroops` from `sponsor`'s budget. Fails with
    /// [`PermissionError::ExceedsPerTxLimit`] above the per-transaction cap,
    /// [`PermissionError::ExceedsTotalLimit`] when the budget or transaction
    /// count is exhausted, and [`PermissionError::Unauthorized`] for any relayer
    /// other than the configured one. Returns the remaining budget balance.
    pub fn charge_sponsored_fee(
        env: Env,
        sponsor: Address,
        relayer: Address,
        fee_stroops: i128,
    ) -> Result<i128, PermissionError> {
        relayer.require_auth();
        if Self::is_relayer_frozen(env.clone(), relayer.clone()) {
            return Err(PermissionError::RelayerFrozen);
        }
        sponsorship::charge_fee(&env, &sponsor, &relayer, fee_stroops)
    }

    /// Deactivate `sponsor`'s gas sponsorship policy so no further relayer fees
    /// or deposits can be processed until reconfigured or reactivated.
    pub fn deactivate_sponsorship(env: Env, sponsor: Address) -> Result<(), PermissionError> {
        sponsorship::deactivate(&env, &sponsor)
    }

    /// Reactivate a previously deactivated gas sponsorship policy without
    /// overwriting its remaining transaction count or balance.
    pub fn reactivate_sponsorship(env: Env, sponsor: Address) -> Result<(), PermissionError> {
        sponsorship::reactivate_sponsorship(&env, &sponsor)
    }

    /// Update the per-transaction fee cap and add to the remaining sponsored
    /// transaction count for `sponsor`'s policy without resetting balance or
    /// active status.
    pub fn update_sponsorship_limits(
        env: Env,
        sponsor: Address,
        max_fee_per_tx_stroops: i128,
        additional_tx_count: u32,
    ) -> Result<(), PermissionError> {
        sponsorship::update_sponsorship_limits(
            &env,
            &sponsor,
            max_fee_per_tx_stroops,
            additional_tx_count,
        )
    }

    /// Withdraw `amount` of unspent `token` from `sponsor`'s escrowed
    /// sponsorship balance back to `sponsor`, returning the remaining balance.
    pub fn withdraw_sponsorship(
        env: Env,
        sponsor: Address,
        token: Address,
        amount: i128,
    ) -> Result<i128, PermissionError> {
        sponsorship::withdraw(&env, &sponsor, &token, amount)
    }

    /// Returns `sponsor`'s sponsorship policy, if one is configured.
    pub fn get_sponsorship_policy(env: Env, sponsor: Address) -> Option<SponsorshipPolicy> {
        sponsorship::read_policy(&env, &sponsor)
    }

    /// Returns `sponsor`'s remaining sponsorship budget in stroops (0 if unfunded).
    pub fn get_sponsorship_balance(env: Env, sponsor: Address) -> i128 {
        sponsorship::read_balance(&env, &sponsor)
    }

    // ── Multi-sig approvals (issue #687) ────────────────────────────────────

    /// Registers the multi-sig signer set and threshold of `account`. Requires
    /// `account`'s authorization and can only be done once.
    ///
    /// Unrelated to [`Self::grant_multi_owner`], which governs the spending of
    /// a delegated allowance.
    pub fn init_multisig(
        env: Env,
        account: Address,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), MultiSigError> {
        multisig::initialize(&env, account, signers, threshold)
    }

    /// Returns the multi-sig configuration of `account`.
    pub fn get_multisig_config(
        env: Env,
        account: Address,
    ) -> Result<MultiSigConfig, MultiSigError> {
        multisig::get_config(&env, &account)
    }

    /// Opens a multi-sig proposal and returns its id. Requires the
    /// authorization of `proposer`, who counts as the first approval.
    pub fn propose_multisig(
        env: Env,
        account: Address,
        proposer: Address,
        payload_hash: BytesN<32>,
    ) -> Result<u64, MultiSigError> {
        multisig::propose(&env, account, proposer, payload_hash)
    }

    /// Approves a multi-sig proposal and returns whether the threshold has been
    /// reached. Requires `signer`'s authorization.
    pub fn approve_multisig(
        env: Env,
        account: Address,
        signer: Address,
        proposal_id: u64,
    ) -> Result<bool, MultiSigError> {
        multisig::approve(&env, account, signer, proposal_id)
    }

    /// Returns a multi-sig proposal of `account`.
    pub fn get_multisig_proposal(
        env: Env,
        account: Address,
        proposal_id: u64,
    ) -> Result<MultiSigProposal, MultiSigError> {
        multisig::get_proposal(&env, &account, proposal_id)
    }

    // ── Spend tickets (issue #688) ──────────────────────────────────────────

    /// Issues a ticket letting `delegate` spend up to `max_amount` on behalf of
    /// `owner` before `expires_at_ledger`, and returns its id. Requires
    /// `owner`'s authorization.
    pub fn issue_spend_ticket(
        env: Env,
        owner: Address,
        delegate: Address,
        max_amount: i128,
        expires_at_ledger: u32,
    ) -> Result<u64, TicketError> {
        tickets::issue(&env, owner, delegate, max_amount, expires_at_ledger)
    }

    /// Redeems `amount` from a ticket and returns the amount still redeemable.
    /// Requires the ticket delegate's authorization.
    pub fn redeem_spend_ticket(
        env: Env,
        ticket_id: u64,
        amount: i128,
    ) -> Result<i128, TicketError> {
        tickets::redeem(&env, ticket_id, amount)
    }

    /// Revokes a ticket. Requires the ticket owner's authorization.
    pub fn revoke_spend_ticket(env: Env, ticket_id: u64) -> Result<(), TicketError> {
        tickets::revoke(&env, ticket_id)
    }

    /// Returns a spend ticket.
    pub fn get_spend_ticket(env: Env, ticket_id: u64) -> Result<SpendTicket, TicketError> {
        tickets::get(&env, ticket_id)
    }

    /// Pause new grant creation. Admin-only.
    pub fn pause_grants(env: Env, admin: Address) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;

        let state = PermissionPauseState {
            grants_paused: true,
            updated_at_ledger: env.ledger().sequence(),
        };
        env.storage()
            .instance()
            .set(&DataKey::GrantPauseState, &state);
        bump_instance_ttl(&env);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("gpaused")),
            GrantPauseChangedEvent {
                grants_paused: true,
                changed_by: admin,
                ledger: state.updated_at_ledger,
            },
        );

        Ok(())
    }

    /// Unpause new grant creation. Admin-only.
    pub fn unpause_grants(env: Env, admin: Address) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;

        let state = PermissionPauseState {
            grants_paused: false,
            updated_at_ledger: env.ledger().sequence(),
        };
        env.storage()
            .instance()
            .set(&DataKey::GrantPauseState, &state);
        bump_instance_ttl(&env);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("gpaused")),
            GrantPauseChangedEvent {
                grants_paused: false,
                changed_by: admin,
                ledger: state.updated_at_ledger,
            },
        );

        Ok(())
    }

    /// Read the current grant pause state.
    pub fn get_grant_pause_state(env: Env) -> PermissionPauseState {
        env.storage()
            .instance()
            .get(&DataKey::GrantPauseState)
            .unwrap_or(PermissionPauseState {
                grants_paused: false,
                updated_at_ledger: 0,
            })
    }

    /// Configure the inactivity threshold (in seconds) used by `sweep_inactive`.
    /// Admin-only (issue #338).
    pub fn set_inactivity_threshold(
        env: Env,
        admin: Address,
        threshold_seconds: u64,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;
        if threshold_seconds == 0 {
            return Err(PermissionError::InvalidParam);
        }
        env.storage()
            .instance()
            .set(&DataKey::InactivityThreshold, &threshold_seconds);
        bump_instance_ttl(&env);
        Ok(())
    }

    /// Read the currently configured inactivity threshold (seconds). Returns
    /// `0` when the admin has not configured one yet.
    pub fn get_inactivity_threshold(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::InactivityThreshold)
            .unwrap_or(0)
    }

    /// Auto-revoke a permission that has never been spent against and has sat
    /// idle past the configured inactivity threshold (issue #338).
    ///
    /// Reclaims on-chain storage from grants that were created but never
    /// used. Callable by anyone — the eligibility rules (zero spend, elapsed
    /// threshold, still `Active`) are the sole gate, not caller identity.
    ///
    /// Returns `Ok(true)` when the permission was revoked, `Ok(false)` when
    /// it exists but is not (yet) eligible (has spend, isn't `Active`, or the
    /// threshold hasn't elapsed). Returns `Err(PermissionNotFound)` when no permission
    /// exists for the pair, and `Err(InactivityThresholdNotSet)` when the
    /// admin has not configured a threshold.
    pub fn sweep_inactive(
        env: Env,
        owner: Address,
        delegate: Address,
        caller: Address,
    ) -> Result<bool, PermissionError> {
        caller.require_auth();

        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let mut record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;

        if record.status != PermissionStatus::Active || record.spent != 0 {
            return Ok(false);
        }

        let threshold = Self::get_inactivity_threshold(env.clone());
        if threshold == 0 {
            return Err(PermissionError::InactivityThresholdNotSet);
        }

        let inactive_since = record.created_at.saturating_add(threshold);
        if env.ledger().timestamp() < inactive_since {
            return Ok(false);
        }

        record.status = PermissionStatus::Revoked;
        env.storage().persistent().set(&key, &record);
        extend_persistent_ttl_if_needed(&env, &key);

        let user_perms_key = DataKey::UserPermissions(owner.clone());
        let mut delegates: Vec<Address> = env
            .storage()
            .persistent()
            .get(&user_perms_key)
            .unwrap_or(Vec::new(&env));
        if let Some(index) = delegates.first_index_of(&delegate) {
            delegates.remove(index);
            env.storage().persistent().set(&user_perms_key, &delegates);
            extend_persistent_ttl_if_needed(&env, &user_perms_key);
        }

        Self::remove_from_address_index(
            &env,
            &DataKey::DelegatePermissions(delegate.clone()),
            &owner,
        );
        env.storage()
            .persistent()
            .remove(&DataKey::PendingDecrement(owner.clone(), delegate.clone()));

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("autorevk"),
                delegate.clone(),
            ),
            PermissionRevokedEvent {
                owner: owner.clone(),
                delegate: delegate.clone(),
            },
        );

        // Cascade: auto-revoking a permission also revokes every child
        // permission granted under it, matching `revoke` (issue #332).
        Self::revoke_children(&env, &owner, &delegate);

        Self::append_audit_log(&env, &owner, &delegate, caller, symbol_short!("autorevk"));

        Ok(true)
    }

    /// Transitions a permission whose TTL has elapsed from `Active` to
    /// `Expired`, making the `PermissionStatus::Expired` variant reachable
    /// in stored state rather than only computed on the fly. `is_active`,
    /// `can_spend`, and `get_delegate_status` already treat an
    /// on-the-fly-expired `Active` record as not spendable, so this is a
    /// bookkeeping transition rather than a behavior change for those
    /// reads — it lets `get_permission`/`get_multi_permission` callers see
    /// `Expired` in the stored `status` field without recomputing it
    /// themselves. Returns `Ok(true)` if a transition occurred, `Ok(false)`
    /// if the record was not eligible (already non-`Active`, or not yet
    /// past its expiry).
    pub fn sweep_expired(
        env: Env,
        owner: Address,
        delegate: Address,
        caller: Address,
    ) -> Result<bool, PermissionError> {
        caller.require_auth();

        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let mut record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;

        if record.status != PermissionStatus::Active {
            return Ok(false);
        }
        let effective_expiry = Self::effective_expiry(&env, &record);
        if env.ledger().sequence() < effective_expiry {
            return Ok(false);
        }

        record.status = PermissionStatus::Expired;
        env.storage().persistent().set(&key, &record);

        Self::append_audit_log(&env, &owner, &delegate, caller, symbol_short!("expired"));

        Ok(true)
    }

    /// Bounded batch version of [`Self::sweep_expired`].
    ///
    /// Callable by anyone. Up to `MAX_SWEEP_BATCH` (50) `(owner, delegate)` pairs can be provided.
    /// Iterates through the pairs, updating eligible records to `PermissionStatus::Expired`.
    /// Returns the number of transitioned records.
    pub fn sweep_expired_batch(
        env: Env,
        pairs: Vec<(Address, Address)>,
        caller: Address,
    ) -> Result<u32, PermissionError> {
        caller.require_auth();

        if pairs.is_empty() || pairs.len() > MAX_SWEEP_BATCH_SIZE {
            return Err(PermissionError::InvalidParam);
        }

        let mut transitioned: u32 = 0;
        for (owner, delegate) in pairs.iter() {
            let key = DataKey::Permission(owner.clone(), delegate.clone());
            if let Some(mut record) = env.storage().persistent().get::<_, PermissionRecord>(&key) {
                let effective_expiry = Self::effective_expiry(&env, &record);
                if record.status == PermissionStatus::Active
                    && env.ledger().sequence() >= effective_expiry
                {
                    record.status = PermissionStatus::Expired;
                    env.storage().persistent().set(&key, &record);
                    Self::append_audit_log(
                        &env,
                        &owner,
                        &delegate,
                        caller.clone(),
                        symbol_short!("expired"),
                    );
                    transitioned += 1;
                }
            }
        }

        Ok(transitioned)
    }

    /// Prunes a permission record that has been expired for more than
    /// `PRUNE_EXPIRATION_THRESHOLD_LEDGERS` (100,000 ledgers) from persistent storage,
    /// reclaiming contract rent and eliminating blockchain state bloat (issue #374).
    ///
    /// Callable by any keeper bot with authentication.
    /// Returns `Ok(true)` if the permission was pruned, or `Ok(false)` if the
    /// permission is active or has not yet reached the expiration threshold.
    /// Returns `Err(PermissionError::PermissionNotFound)` if the permission does not exist.
    pub fn prune_expired_permission(
        env: Env,
        owner: Address,
        delegate: Address,
        keeper: Address,
    ) -> Result<bool, PermissionError> {
        keeper.require_auth();

        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;

        let current_ledger = env.ledger().sequence();
        let effective_expiry = Self::effective_expiry(&env, &record);
        if current_ledger.saturating_sub(effective_expiry) <= PRUNE_EXPIRATION_THRESHOLD_LEDGERS {
            return Ok(false);
        }

        // Delete primary permission record from persistent storage
        env.storage().persistent().remove(&key);

        // Clean up secondary persistent storage entries associated with this permission.
        // Note: `DataKey::RecurringQuota(owner, delegate)` is intentionally preserved
        // so lifetime caps survive revoke/prune cycles (see docs/architecture/contracts.md).
        env.storage()
            .persistent()
            .remove(&DataKey::PendingDecrement(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::PauseMetadata(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Metadata(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::MerchantAllowlist(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::TimeWindowRestriction(
                owner.clone(),
                delegate.clone(),
            ));
        env.storage()
            .persistent()
            .remove(&DataKey::PermissionScope(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::ExecutionEpoch(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Hierarchy(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Children(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::RollingWindowState(
                owner.clone(),
                delegate.clone(),
            ));
        env.storage()
            .persistent()
            .remove(&DataKey::UsageStats(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::RelayerNonce(owner.clone(), delegate.clone()));

        // Clean up only the channel nonce lanes tracked as active for this pair.
        let active_channels_key = DataKey::ActiveChannels(owner.clone(), delegate.clone());
        if let Some(active_channels) = env
            .storage()
            .persistent()
            .get::<DataKey, Vec<u32>>(&active_channels_key)
        {
            for channel_id in active_channels.iter() {
                env.storage().persistent().remove(&DataKey::ChannelNonce(
                    owner.clone(),
                    delegate.clone(),
                    channel_id,
                ));
            }
            env.storage().persistent().remove(&active_channels_key);
        }

        env.storage()
            .persistent()
            .remove(&DataKey::LastSpendLedger(owner.clone(), delegate.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::LastSpendTimestamp(
                owner.clone(),
                delegate.clone(),
            ));

        // Remove delegate from owner's user permissions index
        let user_perms_key = DataKey::UserPermissions(owner.clone());
        let mut delegates: Vec<Address> = env
            .storage()
            .persistent()
            .get(&user_perms_key)
            .unwrap_or(Vec::new(&env));
        if let Some(index) = delegates.first_index_of(&delegate) {
            delegates.remove(index);
            if delegates.is_empty() {
                env.storage().persistent().remove(&user_perms_key);
            } else {
                env.storage().persistent().set(&user_perms_key, &delegates);
            }
        }

        // Remove owner from delegate's reverse permissions index
        let delegate_perms_key = DataKey::DelegatePermissions(delegate.clone());
        if let Some(mut owners) = env
            .storage()
            .persistent()
            .get::<DataKey, Vec<Address>>(&delegate_perms_key)
        {
            if let Some(index) = owners.first_index_of(&owner) {
                owners.remove(index);
                if owners.is_empty() {
                    env.storage().persistent().remove(&delegate_perms_key);
                } else {
                    env.storage().persistent().set(&delegate_perms_key, &owners);
                }
            }
        }

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("pruned")),
            PermissionPrunedEvent {
                owner,
                delegate,
                keeper,
                pruned_at_ledger: current_ledger,
            },
        );

        Ok(true)
    }

    /// Bounded batch version of [`Self::sweep_inactive`].
    ///
    /// Callable by anyone. Up to `MAX_SWEEP_BATCH` (50) `(owner, delegate)` pairs can be provided.
    /// Iterates through the pairs, revoking inactive permissions that have sat idle past the inactivity threshold.
    /// Returns the number of transitioned records.
    pub fn sweep_inactive_batch(
        env: Env,
        pairs: Vec<(Address, Address)>,
        caller: Address,
    ) -> Result<u32, PermissionError> {
        caller.require_auth();

        if pairs.is_empty() || pairs.len() > MAX_SWEEP_BATCH_SIZE {
            return Err(PermissionError::InvalidParam);
        }

        let threshold = Self::get_inactivity_threshold(env.clone());
        if threshold == 0 {
            return Err(PermissionError::InactivityThresholdNotSet);
        }

        let current_time = env.ledger().timestamp();
        let mut transitioned: u32 = 0;

        for (owner, delegate) in pairs.iter() {
            let key = DataKey::Permission(owner.clone(), delegate.clone());
            if let Some(mut record) = env.storage().persistent().get::<_, PermissionRecord>(&key) {
                if record.status == PermissionStatus::Active
                    && record.spent == 0
                    && current_time >= record.created_at.saturating_add(threshold)
                {
                    record.status = PermissionStatus::Revoked;
                    env.storage().persistent().set(&key, &record);
                    extend_persistent_ttl_if_needed(&env, &key);

                    let user_perms_key = DataKey::UserPermissions(owner.clone());
                    let mut delegates: Vec<Address> = env
                        .storage()
                        .persistent()
                        .get(&user_perms_key)
                        .unwrap_or(Vec::new(&env));
                    if let Some(index) = delegates.first_index_of(&delegate) {
                        delegates.remove(index);
                        env.storage().persistent().set(&user_perms_key, &delegates);
                        extend_persistent_ttl_if_needed(&env, &user_perms_key);
                    }

                    Self::remove_from_address_index(
                        &env,
                        &DataKey::DelegatePermissions(delegate.clone()),
                        &owner,
                    );
                    env.storage()
                        .persistent()
                        .remove(&DataKey::PendingDecrement(owner.clone(), delegate.clone()));

                    env.events().publish(
                        (
                            symbol_short!("perm"),
                            symbol_short!("autorevk"),
                            delegate.clone(),
                        ),
                        PermissionRevokedEvent {
                            owner: owner.clone(),
                            delegate: delegate.clone(),
                        },
                    );

                    // Cascade: auto-revoking a permission also revokes every
                    // child permission granted under it (issue #332).
                    Self::revoke_children(&env, &owner, &delegate);

                    Self::append_audit_log(
                        &env,
                        &owner,
                        &delegate,
                        caller.clone(),
                        symbol_short!("autorevk"),
                    );

                    transitioned += 1;
                }
            }
        }

        Ok(transitioned)
    }

    /// Configure the delay before a scheduled allowance decrease can execute.
    /// Admin-only; values are bounded to prevent disabling the security delay.
    pub fn set_decrease_timelock_secs(
        env: Env,
        admin: Address,
        secs: u64,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;

        if secs == 0 || secs > MAX_DECREASE_TIMELOCK_SECS {
            return Err(PermissionError::InvalidParam);
        }

        env.storage()
            .instance()
            .set(&DataKey::DecreaseTimelockSecs, &secs);
        Ok(())
    }

    /// Returns the configured allowance-decrease timelock in seconds.
    pub fn get_decrease_timelock_secs(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::DecreaseTimelockSecs)
            .unwrap_or(DEFAULT_DECREASE_TIMELOCK_SECS)
    }

    /// Configure the minimum number of ledgers that must elapse between successive
    /// spends for any delegation pair (#324). Admin-only.
    ///
    /// This is the authoritative velocity check and is evaluated against
    /// `env.ledger().sequence()` (#290). Set `interval` to `0` to disable
    /// ledger-based velocity limiting.
    pub fn set_velocity_limit(
        env: Env,
        admin: Address,
        interval: u32,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;

        if interval > MAX_VELOCITY_INTERVAL {
            return Err(PermissionError::InvalidParam);
        }

        let previous: Option<u32> = env.storage().instance().get(&DataKey::MinSpendInterval);

        env.storage()
            .instance()
            .set(&DataKey::MinSpendInterval, &interval);
        bump_instance_ttl(&env);

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("velset"),
                admin.clone(),
            ),
            VelocityLimitSetEvent {
                previous,
                current: interval,
                set_by: admin,
            },
        );

        Ok(())
    }

    /// Returns the currently configured minimum spend interval (in ledgers).
    /// Returns `0` when no velocity limit has been set.
    pub fn get_velocity_limit(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::MinSpendInterval)
            .unwrap_or(0)
    }

    /// Configure an optional wall-clock floor, in seconds, between successive
    /// spends for any delegation pair (#290). Admin-only.
    ///
    /// Evaluated against `env.ledger().timestamp()` in addition to the ledger
    /// sequence interval set by `set_velocity_limit`; a spend must satisfy
    /// both. Set `secs` to `0` to disable the timestamp floor.
    pub fn set_velocity_limit_secs(
        env: Env,
        admin: Address,
        secs: u64,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;

        if secs > MAX_VELOCITY_INTERVAL_SECS {
            return Err(PermissionError::InvalidParam);
        }

        let previous: Option<u64> = env.storage().instance().get(&DataKey::MinSpendIntervalSecs);

        env.storage()
            .instance()
            .set(&DataKey::MinSpendIntervalSecs, &secs);
        bump_instance_ttl(&env);

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("velsecset"),
                admin.clone(),
            ),
            VelocityLimitSecsSetEvent {
                previous,
                current: secs,
                set_by: admin,
            },
        );

        Ok(())
    }

    /// Returns the configured wall-clock velocity floor in seconds, or `0`
    /// when none has been set.
    pub fn get_velocity_limit_secs(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MinSpendIntervalSecs)
            .unwrap_or(0)
    }

    /// Returns the velocity state for an (owner, delegate) pair (#290).
    ///
    /// `last_spend_ledger` / `last_spend_timestamp` are `0` when the pair has
    /// never spent (or spent before timestamp tracking was introduced).
    pub fn get_velocity_state(env: Env, owner: Address, delegate: Address) -> VelocityLimit {
        VelocityLimit {
            min_interval_ledgers: Self::get_velocity_limit(env.clone()),
            last_spend_ledger: env
                .storage()
                .persistent()
                .get(&DataKey::LastSpendLedger(owner.clone(), delegate.clone()))
                .unwrap_or(0),
            min_interval_secs: Self::get_velocity_limit_secs(env.clone()),
            last_spend_timestamp: env
                .storage()
                .persistent()
                .get(&DataKey::LastSpendTimestamp(owner, delegate))
                .unwrap_or(0),
        }
    }

    /// Configure the rolling-window velocity cap (issue #368). Admin-only.
    ///
    /// Even a delegate that keeps every transaction under `limit_per_tx` cannot
    /// move more than `max_spend_in_window` within any `window_ledgers`-long
    /// sliding window. Set `max_spend_in_window` to `0` to disable the cap; a
    /// non-zero cap requires a non-zero `window_ledgers`.
    pub fn set_rolling_window_limit(
        env: Env,
        admin: Address,
        window_ledgers: u32,
        max_spend_in_window: i128,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;

        if max_spend_in_window < 0
            || window_ledgers > MAX_ROLLING_WINDOW_LEDGERS
            || (max_spend_in_window > 0 && window_ledgers == 0)
        {
            return Err(PermissionError::InvalidParam);
        }

        let previous = Self::rolling_window_config(&env);
        let config = RollingWindowLimit {
            window_ledgers,
            max_spend_in_window,
            current_window_spend: 0,
            window_start_ledger: 0,
        };
        env.storage()
            .instance()
            .set(&DataKey::RollingWindowConfig, &config);
        bump_instance_ttl(&env);

        env.events().publish(
            (symbol_short!("perm"), symbol_short!("rwset")),
            RollingWindowSetEvent {
                previous_window_ledgers: previous.as_ref().map(|p| p.window_ledgers).unwrap_or(0),
                previous_max_spend: previous
                    .as_ref()
                    .map(|p| p.max_spend_in_window)
                    .unwrap_or(0),
                window_ledgers,
                max_spend_in_window,
                set_by: admin,
            },
        );

        Ok(())
    }

    /// Returns the configured rolling-window cap, or a zeroed value when unset.
    pub fn get_rolling_window_limit(env: Env) -> RollingWindowLimit {
        Self::rolling_window_config(&env).unwrap_or(RollingWindowLimit {
            window_ledgers: 0,
            max_spend_in_window: 0,
            current_window_spend: 0,
            window_start_ledger: 0,
        })
    }

    /// Returns the current rolling-window state for an (owner, delegate) pair
    /// after applying any pending window roll-over (issue #368).
    pub fn get_rolling_window_state(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> RollingWindowLimit {
        Self::load_rolling_window_state(&env, &owner, &delegate)
    }

    /// Returns contract name and semantic version for deployment verification (issue #103).
    pub fn version(env: Env) -> ContractVersion {
        ContractVersion {
            name: Symbol::new(&env, CONTRACT_NAME),
            semver: Symbol::new(&env, CONTRACT_SEMVER),
        }
    }

    /// Allow or forbid self-delegation globally. Admin-only (issue #182).
    pub fn set_allow_self_delegation(
        env: Env,
        admin: Address,
        allow: bool,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;
        env.storage()
            .instance()
            .set(&DataKey::AllowSelfDelegation, &allow);
        bump_instance_ttl(&env);
        Ok(())
    }

    /// Register an approved `PermissionMetadata.schema` identifier. Admin-only (issue #328).
    pub fn register_schema(
        env: Env,
        admin: Address,
        schema: Symbol,
    ) -> Result<(), PermissionError> {
        Self::require_admin(&env, &admin)?;

        let mut registry: Vec<Symbol> = env
            .storage()
            .instance()
            .get(&DataKey::SchemaRegistry)
            .unwrap_or_else(|| Vec::new(&env));
        if !registry.contains(&schema) {
            registry.push_back(schema.clone());
            env.storage()
                .instance()
                .set(&DataKey::SchemaRegistry, &registry);
        }
        bump_instance_ttl(&env);

        env.events().publish(
            (
                symbol_short!("perm"),
                symbol_short!("schemreg"),
                admin.clone(),
            ),
            SchemaRegisteredEvent { admin, schema },
        );

        Ok(())
    }

    /// Returns the list of approved metadata schema identifiers (issue #328).
    pub fn get_registered_schemas(env: Env) -> Vec<Symbol> {
        env.storage()
            .instance()
            .get(&DataKey::SchemaRegistry)
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Grants a permission and stores optional metadata hash (issue #181).
    ///
    /// Grants a permission and stores optional metadata hash (issue #181).
    ///
    /// When `metadata` is provided, its `schema` must already be registered
    /// via `register_schema` — unregistered schemas are rejected with
    /// `PermissionError::UnknownSchema` and no grant is recorded (issue #328).
    ///
    /// This is a **first grant**: like [`Self::grant`], it rejects a live
    /// (Active/Paused) existing permission with `PermissionError::AlreadyGranted`
    /// (issue #51). Use [`Self::re_grant_with_metadata`] to replace one.
    pub fn grant_with_metadata(
        env: Env,
        owner: Address,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
        metadata: Option<PermissionMetadata>,
    ) -> Result<(), PermissionError> {
        Self::validate_metadata_schema(&env, &metadata)?;
        Self::grant_impl(
            env.clone(),
            owner.clone(),
            delegate.clone(),
            limit_total,
            limit_per_tx,
            allowed_merchants,
            ttl_ledgers,
            false,
            None,
        )?;
        Self::store_metadata(&env, &owner, &delegate, metadata);
        Ok(())
    }

    /// Explicitly replaces an existing permission while storing optional
    /// metadata (issue #51). Semantics mirror [`Self::re_grant`] combined with
    /// the metadata handling of [`Self::grant_with_metadata`]: permitted on a
    /// live permission, fails with `PermissionError::PermissionNotFound` if no
    /// record exists, and the granted event reports the previous spent amount.
    ///
    /// Unlike [`Self::re_grant`], this entrypoint does **not** clear an
    /// existing [`ScopedPermissionConfig`] (issue #369). It exists to change
    /// limits/metadata, so dropping the function scope here would silently
    /// widen the delegate's authority as a side effect of a limit bump. The
    /// scope is preserved verbatim; an owner who wants to drop it uses
    /// [`Self::re_grant`] (clears) or [`Self::set_permission_scope`] with
    /// `None` (clears without touching limits).
    pub fn re_grant_with_metadata(
        env: Env,
        owner: Address,
        delegate: Address,
        limit_total: i128,
        limit_per_tx: i128,
        allowed_merchants: Vec<Address>,
        ttl_ledgers: u32,
        metadata: Option<PermissionMetadata>,
    ) -> Result<(), PermissionError> {
        Self::validate_metadata_schema(&env, &metadata)?;

        // Issue #369: read the live scope before `grant_impl` overwrites the
        // record, then hand it straight back so the narrowest-restriction
        // path is the default on the metadata entrypoint.
        let preserved_scope: Option<ScopedPermissionConfig> =
            Self::load_scope(&env, &owner, &delegate);

        Self::grant_impl(
            env.clone(),
            owner.clone(),
            delegate.clone(),
            limit_total,
            limit_per_tx,
            allowed_merchants,
            ttl_ledgers,
            true,
            preserved_scope,
        )?;
        Self::store_metadata(&env, &owner, &delegate, metadata);
        Ok(())
    }

    /// Rejects metadata whose `schema` is not in the approved registry (issue #328).
    fn validate_metadata_schema(
        env: &Env,
        metadata: &Option<PermissionMetadata>,
    ) -> Result<(), PermissionError> {
        if let Some(ref m) = metadata {
            let registry: Vec<Symbol> = env
                .storage()
                .instance()
                .get(&DataKey::SchemaRegistry)
                .unwrap_or_else(|| Vec::new(env));
            if !registry.contains(&m.schema) {
                return Err(PermissionError::UnknownSchema);
            }
        }
        Ok(())
    }

    /// Stores provided metadata, or clears any stale metadata from a previous
    /// grant so `get_metadata` never returns a hash that belongs to an older
    /// policy.
    fn store_metadata(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        metadata: Option<PermissionMetadata>,
    ) {
        let meta_key = DataKey::Metadata(owner.clone(), delegate.clone());
        match metadata {
            Some(m) => env.storage().persistent().set(&meta_key, &m),
            None => {
                if env.storage().persistent().has(&meta_key) {
                    env.storage().persistent().remove(&meta_key);
                }
            }
        }
    }

    /// Returns optional metadata for a permission grant (issue #181).
    pub fn get_metadata(env: Env, owner: Address, delegate: Address) -> Option<PermissionMetadata> {
        env.storage()
            .persistent()
            .get(&DataKey::Metadata(owner, delegate))
    }

    /// Writes a `(owner, delegate)` pair's function scope, or removes the slot
    /// entirely when `scope` is `None` (issue #369). Removal — rather than
    /// storing an empty config — keeps an unscoped delegation byte-identical
    /// to one that was never scoped.
    fn store_scope(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        scope: Option<ScopedPermissionConfig>,
    ) {
        let scope_key = DataKey::PermissionScope(owner.clone(), delegate.clone());
        match scope {
            Some(s) => {
                env.storage().persistent().set(&scope_key, &s);
                extend_persistent_ttl_if_needed(env, &scope_key);
            }
            None => {
                if env.storage().persistent().has(&scope_key) {
                    env.storage().persistent().remove(&scope_key);
                }
            }
        }
    }

    /// Reads a `(owner, delegate)` pair's function scope, or `None` when the
    /// delegation is unscoped or unknown (issue #369).
    fn load_scope(
        env: &Env,
        owner: &Address,
        delegate: &Address,
    ) -> Option<ScopedPermissionConfig> {
        env.storage()
            .persistent()
            .get(&DataKey::PermissionScope(owner.clone(), delegate.clone()))
    }

    /// Returns the merchant restriction configured under the spending
    /// permission for the given delegation pair, or `None` when no
    /// permission exists or the whitelist is empty.
    ///
    /// This is a read-only getter; it does not mutate allowance counters
    /// or TTLs.
    pub fn get_merchant_restriction(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Option<MerchantRestriction> {
        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let record: PermissionRecord = env.storage().persistent().get(&key)?;

        let merchant = record.allowed_merchants.get(0);

        Some(MerchantRestriction {
            owner,
            delegate,
            merchant,
        })
    }

    /// Returns the full whitelisted-merchant list for a delegation pair,
    /// bounded by `MAX_MERCHANTS_PER_PERMISSION`. Returns `None` when no
    /// permission record exists; an empty `Vec` when the record exists but
    /// has no merchant restriction configured.
    pub fn get_merchant_restrictions(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Option<MerchantRestrictionView> {
        let key = DataKey::Permission(owner, delegate);
        let record: PermissionRecord = env.storage().persistent().get(&key)?;
        Some(MerchantRestrictionView {
            merchants: record.allowed_merchants,
        })
    }

    /// Returns a compact receipt for an existing permission grant (issue #180).
    /// Includes active status derived from stored state and current ledger.
    pub fn get_receipt(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Result<PermissionReceipt, PermissionError> {
        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let record: PermissionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(PermissionError::PermissionNotFound)?;

        let active = matches!(record.status, PermissionStatus::Active)
            && env.ledger().sequence() < Self::effective_expiry(&env, &record);

        Ok(PermissionReceipt {
            owner,
            delegate,
            limit: record.limit_total,
            expires_at_ledger: Self::effective_expiry(&env, &record),
            active,
        })
    }

    /// Returns on-chain usage analytics for a (owner, delegate) delegation.
    /// A pair with no recorded spends yet returns all-zero stats.
    pub fn get_usage_stats(env: Env, owner: Address, delegate: Address) -> PermissionUsageStats {
        env.storage()
            .persistent()
            .get(&DataKey::UsageStats(owner, delegate))
            .unwrap_or(PermissionUsageStats {
                total_spends: 0,
                total_spent: 0,
                average_spend: 0,
                largest_spend: 0,
                first_spend_ledger: 0,
                last_spend_ledger: 0,
            })
    }

    /// Returns non-truncating usage telemetry for a (owner, delegate)
    /// delegation, including a BPS-denominated average spend that avoids
    /// the coarse rounding plain integer division produces on
    /// `PermissionUsageStats::average_spend`. A pair with no recorded
    /// spends returns zeroed stats with `last_spend_ledger: None`.
    pub fn get_usage_stats_bps(env: Env, owner: Address, delegate: Address) -> UsageStatsView {
        let stats = Self::get_usage_stats(env, owner, delegate);

        let average_spent_bps = if stats.total_spends == 0 {
            0
        } else {
            let total_spent_u = if stats.total_spent < 0 {
                0i128
            } else {
                stats.total_spent
            };
            total_spent_u
                .saturating_mul(10_000)
                .checked_div(stats.total_spends as i128)
                .unwrap_or(0) as u64
        };

        UsageStatsView {
            spend_count: stats.total_spends,
            total_spent: stats.total_spent,
            average_spent_bps,
            last_spend_ledger: if stats.total_spends == 0 {
                None
            } else {
                Some(stats.last_spend_ledger)
            },
        }
    }

    /// Returns the total spent amount and the ledger sequence of the most
    /// recent delegated spend for a (owner, delegate) pair.
    pub fn get_permission_usage(env: Env, owner: Address, delegate: Address) -> PermissionUsage {
        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let spent = if let Some(record) = env
            .storage()
            .persistent()
            .get::<DataKey, PermissionRecord>(&key)
        {
            record.spent
        } else {
            0
        };

        let last_spend_ledger = env
            .storage()
            .persistent()
            .get::<DataKey, u32>(&DataKey::LastSpendLedger(owner, delegate));

        PermissionUsage {
            spent,
            last_spend_ledger,
        }
    }

    /// Returns a compact status view for a delegate: whether they can currently
    /// spend, why not if blocked, and how much allowance remains (issue #100).
    ///
    /// This is a **pure read-only** getter — it never mutates renewal counters,
    /// spend counters, or any other state.
    ///
    /// # Reason codes
    /// | `reason`     | meaning                                              |
    /// |--------------|------------------------------------------------------|
    /// | `"active"`   | delegate can spend right now                         |
    /// | `"not_found"`| no permission record exists for this pair            |
    /// | `"revoked"`  | permission was explicitly revoked                    |
    /// | `"expired"`  | permission TTL has elapsed                           |
    /// | `"exhausted"`| remaining allowance is zero or negative              |
    /// | `"paused"`   | permission is temporarily paused                    |
    pub fn get_delegate_status(env: Env, owner: Address, delegate: Address) -> DelegateStatusView {
        let key = DataKey::Permission(owner, delegate);
        let record: PermissionRecord = match env.storage().persistent().get(&key) {
            Some(r) => r,
            None => {
                return DelegateStatusView {
                    active: false,
                    reason: Symbol::new(&env, "not_found"),
                    remaining: 0,
                }
            }
        };

        let remaining = {
            let raw = recurring_quota::remaining(&env, &record);
            if raw < 0 {
                0
            } else {
                raw
            }
        };

        // Check status field first (handles Revoked and Paused).
        match record.status {
            PermissionStatus::Revoked => {
                return DelegateStatusView {
                    active: false,
                    reason: Symbol::new(&env, "revoked"),
                    remaining: 0,
                }
            }
            PermissionStatus::Paused => {
                return DelegateStatusView {
                    active: false,
                    reason: Symbol::new(&env, "paused"),
                    remaining,
                }
            }
            PermissionStatus::Active | PermissionStatus::Expired => {}
        }

        // Check ledger-based expiry, considering parent-inherited expiry.
        let effective_expiry = Self::effective_expiry(&env, &record);
        if env.ledger().sequence() >= effective_expiry {
            return DelegateStatusView {
                active: false,
                reason: Symbol::new(&env, "expired"),
                remaining,
            };
        }

        // Check allowance exhaustion.
        if remaining == 0 {
            return DelegateStatusView {
                active: false,
                reason: Symbol::new(&env, "exhausted"),
                remaining: 0,
            };
        }

        DelegateStatusView {
            active: true,
            reason: Symbol::new(&env, "active"),
            remaining,
        }
    }

    /// Like `get_delegate_status`, but surfaces `PermissionStatus` directly
    /// instead of a derived `active`/`reason` pair — so a `Revoked`
    /// permission is distinguishable from an `Expired` one without string
    /// matching on `reason`.
    pub fn get_delegate_status_v2(
        env: Env,
        owner: Address,
        delegate: Address,
    ) -> Option<DelegateStatusV2> {
        let key = DataKey::Permission(owner.clone(), delegate.clone());
        let record: PermissionRecord = env.storage().persistent().get(&key)?;

        let effective_expiry = Self::effective_expiry(&env, &record);
        let is_expired = env.ledger().sequence() >= effective_expiry;
        let effective_status = if is_expired && record.status == PermissionStatus::Active {
            PermissionStatus::Expired
        } else {
            record.status.clone()
        };

        let remaining = if effective_status == PermissionStatus::Active {
            let raw = recurring_quota::remaining(&env, &record);
            if raw < 0 {
                0
            } else {
                raw
            }
        } else {
            0
        };

        Some(DelegateStatusV2 {
            owner,
            delegate,
            status: effective_status,
            remaining,
            expires_at_ledger: record.expires_at_ledger,
        })
    }

    /// Quick-check whether a permission is currently active (exists, has
    /// `Active` status, and has not expired).
    pub fn is_active(env: Env, owner: Address, delegate: Address) -> bool {
        let key = DataKey::Permission(owner, delegate);
        let record: PermissionRecord = match env.storage().persistent().get(&key) {
            Some(r) => r,
            None => return false,
        };
        if record.status != PermissionStatus::Active {
            return false;
        }
        env.ledger().sequence() < Self::effective_expiry(&env, &record)
    }

    /// Returns one page of the retained audit log for a (owner, delegate) pair.
    /// The cursor is a zero-based logical offset and each page contains at most
    /// `MAX_AUDIT_PAGE_SIZE` entries.
    pub fn get_audit_log_page(
        env: Env,
        owner: Address,
        delegate: Address,
        cursor: Option<u32>,
    ) -> AuditTrailPage {
        let storage = env.storage().persistent();
        let count_key = DataKey::AuditLogCount(owner.clone(), delegate.clone());
        let start = cursor.unwrap_or(0);
        let mut entries = Vec::new(&env);

        if let Some(total_entries) = storage.get::<_, u32>(&count_key) {
            let first = start.min(total_entries);
            let end = first.saturating_add(MAX_AUDIT_PAGE_SIZE).min(total_entries);
            let oldest_slot: u32 = storage
                .get(&DataKey::AuditLogStart(owner.clone(), delegate.clone()))
                .unwrap_or(0);
            for logical_index in first..end {
                let physical_index = (oldest_slot + logical_index) % MAX_AUDIT_ENTRIES;
                if let Some(entry) = storage.get(&DataKey::AuditLogAt(
                    owner.clone(),
                    delegate.clone(),
                    physical_index,
                )) {
                    entries.push_back(entry);
                }
            }
            return AuditTrailPage {
                entries,
                total_entries,
                next_cursor: if end < total_entries { Some(end) } else { None },
            };
        }

        // Read pre-indexed logs during the storage migration window. New
        // writes migrate this bounded legacy vector into indexed entries.
        let legacy: Vec<AuditLogEntry> = storage
            .get(&DataKey::AuditLog(owner, delegate))
            .unwrap_or_else(|| Vec::new(&env));
        let total_entries = legacy.len();
        let first = start.min(total_entries);
        let end = first.saturating_add(MAX_AUDIT_PAGE_SIZE).min(total_entries);
        for i in first..end {
            if let Some(entry) = legacy.get(i) {
                entries.push_back(entry);
            }
        }
        AuditTrailPage {
            entries,
            total_entries,
            next_cursor: if end < total_entries { Some(end) } else { None },
        }
    }

    /// Appends an `AuditLogEntry` to the persistent log for `(owner, delegate)`.
    /// Called internally after any state-changing operation.
    fn append_audit_log(
        env: &Env,
        owner: &Address,
        delegate: &Address,
        actor: Address,
        action: Symbol,
    ) {
        let storage = env.storage().persistent();
        let count_key = DataKey::AuditLogCount(owner.clone(), delegate.clone());
        let start_key = DataKey::AuditLogStart(owner.clone(), delegate.clone());
        let mut start: u32 = storage.get(&start_key).unwrap_or(0);
        let mut count: u32 = match storage.get(&count_key) {
            Some(count) => count,
            None => {
                let legacy: Vec<AuditLogEntry> = storage
                    .get(&DataKey::AuditLog(owner.clone(), delegate.clone()))
                    .unwrap_or_else(|| Vec::new(env));
                let legacy_count = legacy.len().min(MAX_AUDIT_ENTRIES);
                for i in 0..legacy_count {
                    if let Some(entry) = legacy.get(i) {
                        storage.set(
                            &DataKey::AuditLogAt(owner.clone(), delegate.clone(), i),
                            &entry,
                        );
                    }
                }
                storage.remove(&DataKey::AuditLog(owner.clone(), delegate.clone()));
                legacy_count
            }
        };
        let slot = if count < MAX_AUDIT_ENTRIES {
            let slot = (start + count) % MAX_AUDIT_ENTRIES;
            count += 1;
            slot
        } else {
            let slot = start;
            start = (start + 1) % MAX_AUDIT_ENTRIES;
            slot
        };
        storage.set(
            &DataKey::AuditLogAt(owner.clone(), delegate.clone(), slot),
            &AuditLogEntry {
                action,
                actor,
                timestamp: env.ledger().timestamp(),
            },
        );
        storage.set(&count_key, &count);
        storage.set(&start_key, &start);
    }

    /// spend. Called from both `execute_spend` and `execute_spend_via_relayer`
    /// so relayed spends are reflected in the same analytics.
    fn record_spend_stats(env: &Env, owner: &Address, delegate: &Address, amount: i128) {
        let key = DataKey::UsageStats(owner.clone(), delegate.clone());
        let ledger = env.ledger().sequence();

        let mut stats: PermissionUsageStats =
            env.storage()
                .persistent()
                .get(&key)
                .unwrap_or(PermissionUsageStats {
                    total_spends: 0,
                    total_spent: 0,
                    average_spend: 0,
                    largest_spend: 0,
                    first_spend_ledger: ledger,
                    last_spend_ledger: ledger,
                });

        if stats.total_spends == 0 {
            stats.first_spend_ledger = ledger;
        }
        stats.total_spends += 1;
        stats.total_spent += amount;
        stats.average_spend = stats.total_spent / stats.total_spends as i128;
        stats.last_spend_ledger = ledger;
        if amount > stats.largest_spend {
            stats.largest_spend = amount;
        }

        env.storage().persistent().set(&key, &stats);
    }

    /// Configures the owner, guardians, and quorum for account recovery.
    /// Can only be called once per `account`.
    pub fn init_recovery(
        env: Env,
        account: Address,
        owner: Address,
        guardians: Vec<Address>,
        required_approvals: u32,
    ) -> Result<(), RecoveryError> {
        recovery::initialize_account(&env, account, owner, guardians, required_approvals)
    }

    /// Submits a recovery request to move `account` to `new_owner`.
    /// The caller must be a configured guardian and counts as the first approval.
    pub fn submit_recovery(
        env: Env,
        guardian: Address,
        account: Address,
        new_owner: Address,
    ) -> Result<RecoveryRequest, RecoveryError> {
        recovery::submit_recovery(&env, guardian, account, new_owner)
    }

    /// Approves a pending recovery request. The caller must be a configured
    /// guardian that has not yet approved.
    pub fn approve_recovery(
        env: Env,
        guardian: Address,
        account: Address,
    ) -> Result<RecoveryRequest, RecoveryError> {
        recovery::approve_recovery(&env, guardian, account)
    }

    /// Executes a recovery request once the quorum is reached and the
    /// cool-down has elapsed. Returns the new owner address.
    pub fn execute_recovery(env: Env, account: Address) -> Result<Address, RecoveryError> {
        recovery::execute_recovery(&env, account)
    }

    /// Cancels a pending recovery request. Only the current owner may cancel.
    pub fn cancel_recovery(
        env: Env,
        owner: Address,
        account: Address,
    ) -> Result<(), RecoveryError> {
        recovery::cancel_recovery(&env, owner, account)
    }

    /// Returns the current owner of an account.
    pub fn get_recovery_owner(env: Env, account: Address) -> Result<Address, RecoveryError> {
        recovery::get_owner(&env, &account)
    }

    /// Returns the guardian set of an account.
    pub fn get_recovery_guardians(
        env: Env,
        account: Address,
    ) -> Result<Vec<Address>, RecoveryError> {
        recovery::get_guardians(&env, &account)
    }

    /// Returns the number of guardian approvals required for an account.
    pub fn get_recovery_quorum(env: Env, account: Address) -> Result<u32, RecoveryError> {
        recovery::get_quorum(&env, &account)
    }

    /// Returns the pending recovery request for an account, if any.
    pub fn get_recovery_request(env: Env, account: Address) -> Option<RecoveryRequest> {
        recovery::get_request(&env, &account)
    }
}

#[cfg(test)]
mod fuzz_tests;
#[cfg(test)]
mod integration_tests;
/// Overflow-arithmetic tests — verifies `overflow-checks = true` is active and
/// that balance/fee helpers abort or return errors on overflow inputs (issue #536).
#[cfg(test)]
mod overflow_arithmetic;
#[cfg(test)]
mod quorum_migration_tests;
#[cfg(test)]
mod test;

#[cfg(test)]
mod absent_key_tests {
    use super::*;
    use soroban_sdk::testutils::Address as _;

    fn absent_pair() -> (Env, Address, Address) {
        let env = Env::default();
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        (env, owner, delegate)
    }
}

#[cfg(test)]
mod audit_log_page_tests {
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};

    #[test]
    fn audit_log_pages_are_bounded_and_keep_the_latest_entries() {
        let env = Env::default();
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let contract_id = env.register(PermissionsContract, ());
        let client = PermissionsContractClient::new(&env, &contract_id);

        env.as_contract(&contract_id, || {
            for timestamp in 0..205u64 {
                env.ledger().set_timestamp(timestamp);
                PermissionsContract::append_audit_log(
                    &env,
                    &owner,
                    &delegate,
                    owner.clone(),
                    symbol_short!("grant"),
                );
            }
        });

        let first = client.get_audit_log_page(&owner, &delegate, &None);
        assert_eq!(first.total_entries, MAX_AUDIT_ENTRIES);
        assert_eq!(first.entries.len(), MAX_AUDIT_PAGE_SIZE);
        assert_eq!(first.entries.get(0).unwrap().timestamp, 5);
        assert_eq!(first.entries.get(19).unwrap().timestamp, 24);
        assert_eq!(first.next_cursor, Some(MAX_AUDIT_PAGE_SIZE));

        let last = client.get_audit_log_page(&owner, &delegate, &Some(180));
        assert_eq!(last.entries.len(), MAX_AUDIT_PAGE_SIZE);
        assert_eq!(last.entries.get(0).unwrap().timestamp, 185);
        assert_eq!(last.entries.get(19).unwrap().timestamp, 204);
        assert_eq!(last.next_cursor, None);
    }

    #[test]
    fn first_audit_write_migrates_legacy_vector_to_indexed_storage() {
        let env = Env::default();
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let contract_id = env.register(PermissionsContract, ());
        let client = PermissionsContractClient::new(&env, &contract_id);
        let legacy = soroban_sdk::vec![
            &env,
            AuditLogEntry {
                action: symbol_short!("grant"),
                actor: owner.clone(),
                timestamp: 1,
            },
            AuditLogEntry {
                action: symbol_short!("revoke"),
                actor: owner.clone(),
                timestamp: 2,
            },
        ];

        env.as_contract(&contract_id, || {
            env.storage()
                .persistent()
                .set(&DataKey::AuditLog(owner.clone(), delegate.clone()), &legacy);
            PermissionsContract::append_audit_log(
                &env,
                &owner,
                &delegate,
                owner.clone(),
                symbol_short!("renew"),
            );
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::AuditLog(owner.clone(), delegate.clone())));
        });

        let page = client.get_audit_log_page(&owner, &delegate, &None);
        assert_eq!(page.total_entries, 3);
        assert_eq!(page.entries.len(), 3);
        assert_eq!(
            page.entries.get(2).unwrap().timestamp,
            env.ledger().timestamp()
        );
    }
}

#[cfg(test)]
mod recurring_quota_tests;

/// Tests for the non-zero `ttl_ledgers` guard (issue #10).
#[cfg(test)]
mod ttl_guard_tests {
    use super::*;
    use soroban_sdk::testutils::{storage::Instance as _, Address as _, Ledger};

    const SEQUENCE: u32 = 100;

    fn setup(env: &Env) -> PermissionsContractClient<'_> {
        env.mock_all_auths();
        env.ledger().set_sequence_number(SEQUENCE);
        let contract_id = env.register(PermissionsContract, ());
        PermissionsContractClient::new(env, &contract_id)
    }

    #[test]
    fn grant_rejects_zero_ttl() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        assert_eq!(
            client.try_grant(&owner, &delegate, &1_000, &100, &merchants, &0),
            Err(Ok(PermissionError::InvalidTtl))
        );
        // Nothing may be recorded by a rejected grant.
        assert!(client.try_get_permission(&owner, &delegate).is_err());
    }

    #[test]
    fn grant_accepts_ttl_of_one() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        assert_eq!(
            client.try_grant(&owner, &delegate, &1_000, &100, &merchants, &1),
            Ok(Ok(()))
        );
        let record = client.get_permission(&owner, &delegate);
        assert_eq!(record.status, PermissionStatus::Active);
        assert_eq!(record.expires_at_ledger, SEQUENCE + 1);
    }

    #[test]
    fn grant_child_rejects_zero_ttl() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let child = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        client.grant(&owner, &delegate, &1_000, &100, &merchants, &1_000);

        assert_eq!(
            client.try_grant_child(&owner, &delegate, &child, &500, &50, &merchants, &0),
            Err(Ok(PermissionError::InvalidTtl))
        );
        assert!(client.try_get_permission(&delegate, &child).is_err());
    }

    #[test]
    fn grant_child_accepts_ttl_of_one() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let child = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        client.grant(&owner, &delegate, &1_000, &100, &merchants, &1_000);

        assert_eq!(
            client.try_grant_child(&owner, &delegate, &child, &500, &50, &merchants, &1),
            Ok(Ok(()))
        );
        let record = client.get_permission(&delegate, &child);
        assert_eq!(record.status, PermissionStatus::Active);
        assert_eq!(record.expires_at_ledger, SEQUENCE + 1);
    }

    #[test]
    fn admin_config_writes_extend_instance_ttl() {
        let env = Env::default();
        env.ledger().set_max_entry_ttl(1_000_000);
        env.ledger().set_min_persistent_entry_ttl(1_000);
        env.ledger().set_sequence_number(100);

        let contract_id = env.register(PermissionsContract, ());
        let client = PermissionsContractClient::new(&env, &contract_id);
        let admin = Address::generate(&env);

        // Initial admin set
        client.set_admin(&admin);

        // Get initial instance TTL
        let initial_ttl = env.as_contract(&contract_id, || env.storage().instance().get_ttl());
        assert!(initial_ttl >= INSTANCE_TTL_THRESHOLD);

        // Advance ledger to let TTL decay below threshold
        let decay = initial_ttl - INSTANCE_TTL_THRESHOLD + 100;
        env.ledger().set_sequence_number(100 + decay);

        // Verify TTL is now below threshold
        let ttl_before = env.as_contract(&contract_id, || env.storage().instance().get_ttl());
        assert!(ttl_before < INSTANCE_TTL_THRESHOLD);

        // Call set_verification_policy (another instance write)
        client.set_verification_policy(&admin, &2u32);

        // Verify TTL was bumped
        let ttl_after = env.as_contract(&contract_id, || env.storage().instance().get_ttl());
        assert!(ttl_after >= INSTANCE_TTL_BUMP);
        assert!(ttl_after > ttl_before);
    }

    #[test]
    fn child_permission_inherits_parent_expiry() {
        let env = Env::default();
        env.ledger().set_max_entry_ttl(1_000_000);
        env.ledger().set_min_persistent_entry_ttl(1_000);
        env.ledger().set_sequence_number(100);

        let contract_id = env.register(PermissionsContract, ());
        let client = PermissionsContractClient::new(&env, &contract_id);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let child = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        // Grant parent permission with 1000 ledger TTL
        client.grant(&owner, &delegate, &1_000, &200, &merchants, &1_000);

        // Grant child permission with 5000 ledger TTL (longer than parent)
        client.grant_child(&owner, &delegate, &child, &500, &100, &merchants, &5_000);

        // Verify child's stored expiry is longer than parent's
        let parent_record = client.get_permission(&owner, &delegate);
        let child_record = client.get_permission(&delegate, &child);
        assert!(child_record.expires_at_ledger > parent_record.expires_at_ledger);

        // Advance ledger so parent expires but child's stored expiry hasn't
        let parent_expiry = parent_record.expires_at_ledger;
        env.ledger().set_sequence_number(parent_expiry + 1);

        // Child's effective expiry should be parent's expiry (inherited)
        let child_receipt = client.get_receipt(&delegate, &child);
        assert!(
            !child_receipt.active,
            "child should be inactive after parent expires"
        );
        assert_eq!(
            child_receipt.expires_at_ledger, parent_expiry,
            "child receipt should show inherited expiry"
        );

        // Verify is_active also shows child as inactive
        let child_active = client.is_active(&delegate, &child);
        assert!(
            !child_active,
            "is_active should return false for child after parent expires"
        );

        // Verify get_delegate_status shows child as expired
        let child_status = client.get_delegate_status(&delegate, &child);
        assert!(!child_status.active);
        assert_eq!(child_status.reason.to_string(), "expired");

        // Verify sweep_expired can transition the child to Expired
        let swept = client
            .try_sweep_expired(&delegate, &child, &owner)
            .unwrap()
            .unwrap();
        assert!(swept, "sweep_expired should transition child");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Task 1 – transfer_permission: ephemeral-session collision + restriction migration
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod transfer_permission_tests {
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};

    const SEQ: u32 = 100;
    const TTL: u32 = 10_000;

    fn setup(env: &Env) -> PermissionsContractClient<'_> {
        env.mock_all_auths();
        env.ledger().set_sequence_number(SEQ);
        env.ledger().set_timestamp(1_000);
        let id = env.register(PermissionsContract, ());
        PermissionsContractClient::new(env, &id)
    }

    #[test]
    fn transfer_migrates_merchant_allowlist() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let old_del = Address::generate(&env);
        let new_del = Address::generate(&env);
        let m = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        client.grant(&owner, &old_del, &1_000, &100, &merchants, &TTL);

        // Attach a MerchantAllowlist to the old delegate.
        let mut ml = soroban_sdk::Vec::new(&env);
        ml.push_back(m.clone());
        client.set_merchant_allowlist(&owner, &old_del, &true, &ml);

        // Transfer; the allowlist must move to new_del.
        client.transfer_permission(&owner, &old_del, &new_del);

        let contract_id = env.register(PermissionsContract, ());
        // Verify via raw storage that old key is gone and new key is present.
        env.as_contract(&contract_id, || {
            // We test indirectly through the client on the original contract.
        });

        // After the transfer the new delegate must still be allowlist-gated.
        // The only merchant was `m`; spending to a different merchant must fail.
        let stranger = Address::generate(&env);
        assert_eq!(
            client.try_can_spend(&owner, &new_del, &100, &stranger),
            Err(Ok(PermissionError::MerchantNotAllowed))
        );
        // Spending to the allowlisted merchant must succeed.
        assert_eq!(client.try_can_spend(&owner, &new_del, &100, &m), Ok(Ok(())));

        // The old delegate must no longer have a usable permission.
        assert!(client.try_can_spend(&owner, &old_del, &100, &m).is_err());
    }

    #[test]
    fn transfer_clears_allowlist_from_old_delegate() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let old_del = Address::generate(&env);
        let new_del = Address::generate(&env);
        let m = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        client.grant(&owner, &old_del, &1_000, &100, &merchants, &TTL);
        let mut ml = soroban_sdk::Vec::new(&env);
        ml.push_back(m.clone());
        client.set_merchant_allowlist(&owner, &old_del, &true, &ml);
        client.transfer_permission(&owner, &old_del, &new_del);

        // Re-granting to old_del with a fresh grant must work (allowlist is gone).
        client.grant(&owner, &old_del, &500, &50, &merchants, &TTL);
        let stranger = Address::generate(&env);
        // No allowlist attached: any merchant is allowed.
        assert_eq!(
            client.try_can_spend(&owner, &old_del, &50, &stranger),
            Ok(Ok(()))
        );
    }

    #[test]
    fn transfer_migrates_time_window_restriction() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let old_del = Address::generate(&env);
        let new_del = Address::generate(&env);
        let m = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        client.grant(&owner, &old_del, &1_000, &100, &merchants, &TTL);

        // Allowed only on Monday (bit 0) between hours 9..17.
        // A ledger timestamp of 1_000 s is on a Thursday, well outside the window.
        client.set_time_window_restriction(
            &owner,
            &old_del,
            &9u32,
            &17u32,
            &0b000_0001u32, // Monday only
        );

        client.transfer_permission(&owner, &old_del, &new_del);

        // The restriction travels: spending outside the window must still be blocked.
        assert_eq!(
            client.try_can_spend(&owner, &new_del, &100, &m),
            Err(Ok(PermissionError::OutsideAuthorizedWindow))
        );
    }

    #[test]
    fn transfer_rejects_active_ephemeral_session_on_new_delegate() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let old_del = Address::generate(&env);
        let new_del = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        env.ledger().set_timestamp(1_000);
        client.grant(&owner, &old_del, &1_000, &100, &merchants, &TTL);

        // Open an ephemeral session for (owner, new_del).
        client.grant_ephemeral_session(
            &owner,
            &SessionKeyConfig {
                session_key: new_del.clone(),
                max_spend_per_session: 500,
                valid_until_ledger: SEQ + 500,
                expires_at: 999_000,
                granted_scopes: OperationScope::AllOperations as u32,
            },
        );

        // Transfer must be rejected because (owner, new_del) already has a session.
        assert_eq!(
            client.try_transfer_permission(&owner, &old_del, &new_del),
            Err(Ok(PermissionError::AlreadyGranted))
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Task 2 – decrease_allowance / execute_decrease_allowance hardening
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod decrease_allowance_tests {
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};

    const SEQ: u32 = 1_000;
    const TS: u64 = 10_000;
    const TTL: u32 = 50_000;

    fn setup(env: &Env) -> PermissionsContractClient<'_> {
        env.mock_all_auths();
        env.ledger().set_sequence_number(SEQ);
        env.ledger().set_timestamp(TS);
        let id = env.register(PermissionsContract, ());
        PermissionsContractClient::new(env, &id)
    }

    #[test]
    fn decrease_allowance_missing_permission_returns_not_found() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);

        assert_eq!(
            client.try_decrease_allowance(&owner, &delegate, &100),
            Err(Ok(PermissionError::PermissionNotFound))
        );
    }

    #[test]
    fn decrease_allowance_revoked_permission_is_rejected() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        client.grant(&owner, &delegate, &1_000, &100, &merchants, &TTL);
        client.revoke(&owner, &delegate);

        assert_eq!(
            client.try_decrease_allowance(&owner, &delegate, &100),
            Err(Ok(PermissionError::Unauthorized))
        );
    }

    #[test]
    fn decrease_allowance_expired_permission_is_rejected() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        // Grant with TTL = 1 → expires at ledger SEQ + 1.
        client.grant(&owner, &delegate, &1_000, &100, &merchants, &1);
        // Advance past expiry.
        env.ledger().set_sequence_number(SEQ + 2);

        assert_eq!(
            client.try_decrease_allowance(&owner, &delegate, &100),
            Err(Ok(PermissionError::Expired))
        );
    }

    #[test]
    fn execute_decrease_allowance_missing_pending_returns_not_found() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        client.grant(&owner, &delegate, &1_000, &100, &merchants, &TTL);

        assert_eq!(
            client.try_execute_decrease_allowance(&owner, &delegate),
            Err(Ok(PermissionError::NotFound))
        );
    }

    #[test]
    fn execute_decrease_allowance_success() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        client.grant(&owner, &delegate, &1_000, &100, &merchants, &TTL);
        client.decrease_allowance(&owner, &delegate, &200);

        // Advance timestamp past the timelock (DEFAULT_DECREASE_TIMELOCK_SECS = 86_400).
        env.ledger()
            .set_timestamp(TS + DEFAULT_DECREASE_TIMELOCK_SECS + 1);

        assert_eq!(
            client.try_execute_decrease_allowance(&owner, &delegate),
            Ok(Ok(()))
        );

        let detail = client.get_allowance_detail(&owner, &delegate);
        assert_eq!(detail.limit, 800);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Task 3 – ttl_ledgers == 0 guard across all six grant entrypoints
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod grant_zero_ttl_tests {
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};

    const SEQ: u32 = 100;

    fn setup(env: &Env) -> PermissionsContractClient<'_> {
        env.mock_all_auths();
        env.ledger().set_sequence_number(SEQ);
        let id = env.register(PermissionsContract, ());
        PermissionsContractClient::new(env, &id)
    }

    fn register_schema(env: &Env, client: &PermissionsContractClient<'_>, admin: &Address) {
        client.set_admin(admin);
        client.register_schema(admin, &soroban_sdk::symbol_short!("v1"));
    }

    #[test]
    fn re_grant_rejects_zero_ttl() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);

        // First create a valid grant so re_grant has something to replace.
        client.grant(&owner, &delegate, &1_000, &100, &merchants, &1_000);

        assert_eq!(
            client.try_re_grant(&owner, &delegate, &1_000, &100, &merchants, &0),
            Err(Ok(PermissionError::InvalidTtl))
        );
    }

    #[test]
    fn grant_scoped_rejects_zero_ttl() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);
        let target = Address::generate(&env);
        let mut fns = soroban_sdk::Vec::new(&env);
        fns.push_back(soroban_sdk::symbol_short!("fn1"));
        let scope = ScopedPermissionConfig {
            target_contract: target,
            allowed_function_symbols: fns,
        };

        assert_eq!(
            client.try_grant_scoped(&owner, &delegate, &1_000, &100, &merchants, &0, &scope),
            Err(Ok(PermissionError::InvalidTtl))
        );
    }

    #[test]
    fn re_grant_scoped_rejects_zero_ttl() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);
        let target = Address::generate(&env);
        let mut fns = soroban_sdk::Vec::new(&env);
        fns.push_back(soroban_sdk::symbol_short!("fn1"));
        let scope = ScopedPermissionConfig {
            target_contract: target,
            allowed_function_symbols: fns,
        };

        // Create the base grant first.
        client.grant(&owner, &delegate, &1_000, &100, &merchants, &1_000);

        assert_eq!(
            client.try_re_grant_scoped(&owner, &delegate, &1_000, &100, &merchants, &0, &scope),
            Err(Ok(PermissionError::InvalidTtl))
        );
    }

    #[test]
    fn grant_with_metadata_rejects_zero_ttl() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);
        let admin = Address::generate(&env);
        register_schema(&env, &client, &admin);

        let meta = PermissionMetadata {
            policy_hash: soroban_sdk::BytesN::from_array(&env, &[1u8; 32]),
            schema: soroban_sdk::symbol_short!("v1"),
        };

        assert_eq!(
            client.try_grant_with_metadata(
                &owner,
                &delegate,
                &1_000,
                &100,
                &merchants,
                &0,
                &Some(meta)
            ),
            Err(Ok(PermissionError::InvalidTtl))
        );
    }

    #[test]
    fn re_grant_with_metadata_rejects_zero_ttl() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);
        let admin = Address::generate(&env);
        register_schema(&env, &client, &admin);

        // Create the base grant first.
        client.grant(&owner, &delegate, &1_000, &100, &merchants, &1_000);

        let meta = PermissionMetadata {
            policy_hash: soroban_sdk::BytesN::from_array(&env, &[1u8; 32]),
            schema: soroban_sdk::symbol_short!("v1"),
        };

        assert_eq!(
            client.try_re_grant_with_metadata(
                &owner,
                &delegate,
                &1_000,
                &100,
                &merchants,
                &0,
                &Some(meta)
            ),
            Err(Ok(PermissionError::InvalidTtl))
        );
    }

    #[test]
    fn grant_multi_owner_rejects_zero_ttl() {
        let env = Env::default();
        let client = setup(&env);
        let owner = Address::generate(&env);
        let delegate = Address::generate(&env);
        let merchants = Vec::<Address>::new(&env);
        let mut owners = soroban_sdk::Vec::new(&env);
        owners.push_back(owner.clone());

        assert_eq!(
            client.try_grant_multi_owner(
                &owner, &owners, &delegate, &1_000, &100, &merchants, &0, &1
            ),
            Err(Ok(PermissionError::InvalidTtl))
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Task 4 – guardian-quorum recovery exposed on PermissionsContract
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod recovery_contract_tests {
    use super::*;
    use crate::recovery::RECOVERY_COOLDOWN_LEDGERS;
    use soroban_sdk::testutils::{storage::Instance as _, Address as _, Ledger};

    const START: u32 = 1_000;

    struct Ctx {
        env: Env,
        contract_id: Address,
        account: Address,
        owner: Address,
        new_owner: Address,
        guardians: soroban_sdk::Vec<Address>,
    }

    impl Ctx {
        fn client(&self) -> PermissionsContractClient<'_> {
            PermissionsContractClient::new(&self.env, &self.contract_id)
        }

        fn guardian(&self, i: u32) -> Address {
            self.guardians.get(i).unwrap()
        }

        fn advance_to(&self, seq: u32) {
            self.env.as_contract(&self.contract_id, || {
                self.env
                    .storage()
                    .instance()
                    .extend_ttl(PERMISSION_TTL_THRESHOLD, PERMISSION_TTL_BUMP)
            });
            self.env.ledger().set_sequence_number(seq);
        }
    }

    fn make_ctx() -> Ctx {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_sequence_number(START);
        let contract_id = env.register(PermissionsContract, ());
        let mut guardians = soroban_sdk::Vec::new(&env);
        guardians.push_back(Address::generate(&env));
        guardians.push_back(Address::generate(&env));
        guardians.push_back(Address::generate(&env));
        Ctx {
            account: Address::generate(&env),
            owner: Address::generate(&env),
            new_owner: Address::generate(&env),
            guardians,
            contract_id,
            env,
        }
    }

    #[test]
    fn full_recovery_lifecycle() {
        let ctx = make_ctx();
        let client = ctx.client();

        // 1. Initialize
        assert_eq!(
            client.try_init_recovery(&ctx.account, &ctx.owner, &ctx.guardians, &2),
            Ok(Ok(()))
        );
        assert_eq!(client.get_recovery_owner(&ctx.account), ctx.owner.clone());
        assert_eq!(client.get_recovery_quorum(&ctx.account), 2u32);
        assert_eq!(
            client.get_recovery_guardians(&ctx.account),
            ctx.guardians.clone()
        );
        assert_eq!(client.get_recovery_request(&ctx.account), None);

        // 2. Submit (guardian 0 is the first approver)
        let req = client.submit_recovery(&ctx.guardian(0), &ctx.account, &ctx.new_owner);
        assert_eq!(req.approvals.len(), 1);
        assert!(client.get_recovery_request(&ctx.account).is_some());

        // 3. Approve (guardian 1 brings it to quorum)
        let req2 = client.approve_recovery(&ctx.guardian(1), &ctx.account);
        assert_eq!(req2.approvals.len(), 2);

        // 4. Attempt execution before cool-down – must fail
        ctx.advance_to(START + RECOVERY_COOLDOWN_LEDGERS - 1);
        assert_eq!(
            client.try_execute_recovery(&ctx.account),
            Err(Ok(RecoveryError::CooldownNotElapsed))
        );

        // 5. Execute after cool-down
        ctx.advance_to(START + RECOVERY_COOLDOWN_LEDGERS);
        assert_eq!(
            client.try_execute_recovery(&ctx.account),
            Ok(Ok(ctx.new_owner.clone()))
        );

        // 6. Owner is now updated
        assert_eq!(
            client.get_recovery_owner(&ctx.account),
            ctx.new_owner.clone()
        );
        assert_eq!(client.get_recovery_request(&ctx.account), None);

        // 7. A second execute must fail (request cleared)
        assert_eq!(
            client.try_execute_recovery(&ctx.account),
            Err(Ok(RecoveryError::NoRequest))
        );
    }

    #[test]
    fn owner_can_cancel_recovery() {
        let ctx = make_ctx();
        let client = ctx.client();

        client.init_recovery(&ctx.account, &ctx.owner, &ctx.guardians, &2);
        client.submit_recovery(&ctx.guardian(0), &ctx.account, &ctx.new_owner);
        client.approve_recovery(&ctx.guardian(1), &ctx.account);

        // Owner cancels before cool-down elapses.
        assert_eq!(
            client.try_cancel_recovery(&ctx.owner, &ctx.account),
            Ok(Ok(()))
        );
        assert_eq!(client.get_recovery_request(&ctx.account), None);

        // Even after the cool-down the cancelled request cannot be executed.
        ctx.advance_to(START + RECOVERY_COOLDOWN_LEDGERS);
        assert_eq!(
            client.try_execute_recovery(&ctx.account),
            Err(Ok(RecoveryError::NoRequest))
        );

        // Owner is still the original.
        assert_eq!(client.get_recovery_owner(&ctx.account), ctx.owner.clone());
    }

    #[test]
    fn non_guardian_cannot_submit() {
        let ctx = make_ctx();
        let client = ctx.client();

        client.init_recovery(&ctx.account, &ctx.owner, &ctx.guardians, &2);
        let outsider = Address::generate(&ctx.env);

        assert_eq!(
            client.try_submit_recovery(&outsider, &ctx.account, &ctx.new_owner),
            Err(Ok(RecoveryError::Unauthorized))
        );
    }

    #[test]
    fn quorum_not_reached_blocks_execution() {
        let ctx = make_ctx();
        let client = ctx.client();

        client.init_recovery(&ctx.account, &ctx.owner, &ctx.guardians, &2);
        // Only one guardian approves (quorum is 2).
        client.submit_recovery(&ctx.guardian(0), &ctx.account, &ctx.new_owner);

        ctx.advance_to(START + RECOVERY_COOLDOWN_LEDGERS);
        assert_eq!(
            client.try_execute_recovery(&ctx.account),
            Err(Ok(RecoveryError::QuorumNotReached))
        );
        assert_eq!(client.get_recovery_owner(&ctx.account), ctx.owner.clone());
    }

    #[test]
    fn double_initialize_is_rejected() {
        let ctx = make_ctx();
        let client = ctx.client();

        client.init_recovery(&ctx.account, &ctx.owner, &ctx.guardians, &2);
        assert_eq!(
            client.try_init_recovery(&ctx.account, &ctx.owner, &ctx.guardians, &2),
            Err(Ok(RecoveryError::AlreadyInitialized))
        );
    }

    #[test]
    fn non_owner_cannot_cancel() {
        let ctx = make_ctx();
        let client = ctx.client();

        client.init_recovery(&ctx.account, &ctx.owner, &ctx.guardians, &2);
        client.submit_recovery(&ctx.guardian(0), &ctx.account, &ctx.new_owner);

        let impostor = Address::generate(&ctx.env);
        assert_eq!(
            client.try_cancel_recovery(&impostor, &ctx.account),
            Err(Ok(RecoveryError::Unauthorized))
        );
        assert!(client.get_recovery_request(&ctx.account).is_some());
    }
}
