//! Operation-level authorization for ephemeral delegated session keys.

use soroban_sdk::{contracttype, Env, Symbol};

/// A bit in a session key's operation allowlist.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum OperationScope {
    /// Allow funding an escrow.
    FundEscrow = 1,
    /// Allow confirming delivery.
    ConfirmDelivery = 2,
    /// Allow submitting a review.
    SubmitReview = 4,
    /// Allow raising a dispute.
    RaiseDispute = 8,
    /// Allow every supported operation.
    AllOperations = 0xFFFF,
}

impl OperationScope {
    /// Returns the operation bit represented by a contract entrypoint name.
    pub fn from_function(env: &Env, function: &Symbol) -> Option<Self> {
        let known = [
            (Symbol::new(env, "fund_escrow"), Self::FundEscrow),
            (Symbol::new(env, "confirm_delivery"), Self::ConfirmDelivery),
            (Symbol::new(env, "submit_review"), Self::SubmitReview),
            (Symbol::new(env, "raise_dispute"), Self::RaiseDispute),
        ];
        known
            .iter()
            .find(|(name, _)| name == function)
            .map(|(_, operation)| *operation)
    }

    /// Returns the numeric bit for this operation.
    pub const fn bit(self) -> u32 {
        self as u32
    }
}

/// Checks that every requested operation bit was granted.
pub fn validate(granted_scopes: u32, requested_operation: OperationScope) -> bool {
    (granted_scopes & requested_operation.bit()) == requested_operation.bit()
}
