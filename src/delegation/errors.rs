use soroban_sdk::contracterror;

#[contracterror]
#[derive(Debug, Eq, PartialEq)]
pub enum PermissionError {
    #[msg("Permission denied")]
    PermissionDenied,

    #[msg("Signature epoch is stale")]
    StaleEpoch,

    #[msg("Invalid authorization signature")]
    InvalidSignature,

    #[msg("Token asset is not authorized for this delegation")]
    AssetNotAuthorized,

    #[msg("Spend exceeds the configured allowance")]
    ExceedsAllowance,

    #[msg("Delegation is paused")]
    DelegationPaused,

    #[msg("Delegation has expired")]
    DelegationExpired,

    #[msg("Account is frozen by circuit breaker")]
    AccountFrozen,

    #[msg("Account is not frozen")]
    AccountNotFrozen,

    #[msg("Multi-factor confirmation required")]
    MultiFactorConfirmationRequired,

    #[msg("Master key confirmation required")]
    MasterKeyConfirmationRequired,

    #[msg("Delegation is still active and cannot be swept")]
    DelegationNotExpired,

    #[msg("Sweep batch exceeds maximum of 50 delegations")]
    SweepBatchTooLarge,

    #[msg("Delegation record not found")]
    DelegationNotFound,

    #[msg("Gas rebate pool has insufficient funds for keeper reward")]
    InsufficientRebatePool,

    #[msg("Nonce is replayed or out of order")]
    InvalidNonce,

    #[msg("Spend amount must be positive")]
    InvalidAmount,

    #[msg("Sub-delegate cannot exceed parent permissions")]
    PrivilegeEscalationAttempt,

    #[msg("Maximum sub-delegation depth exceeded")]
    MaxDelegationDepthExceeded,
}
