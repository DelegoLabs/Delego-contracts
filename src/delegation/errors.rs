use soroban_sdk::contracterror;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum PermissionError {
    PermissionDenied = 1,
    StaleEpoch = 2,
    InvalidSignature = 3,
    AssetNotAuthorized = 4,
    ExceedsAllowance = 5,
    DelegationPaused = 6,
    DelegationExpired = 7,
    AccountFrozen = 8,
    AccountNotFrozen = 9,
    MultiFactorConfirmationRequired = 10,
    MasterKeyConfirmationRequired = 11,
    DelegationNotExpired = 12,
    SweepBatchTooLarge = 13,
    DelegationNotFound = 14,
    InsufficientRebatePool = 15,
    InvalidNonce = 16,
    InvalidAmount = 17,
}
