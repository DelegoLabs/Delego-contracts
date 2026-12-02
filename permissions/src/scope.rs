//! Operation-level allowlisting for ephemeral delegated session keys.

use crate::PermissionError;
use soroban_sdk::contracttype;

/// Operation authorized by a delegated session key. Ordinary variants are
/// single bits and can be combined with bitwise OR. AllOperations preserves
/// the legacy unrestricted session behavior.
#[contracttype]
#[repr(u32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OperationScope {
    /// Fund an escrow.
    FundEscrow = 1,
    /// Confirm delivery.
    ConfirmDelivery = 2,
    /// Submit a review.
    SubmitReview = 4,
    /// Raise a dispute.
    RaiseDispute = 8,
    /// Allow every operation.
    AllOperations = 0xFFFF,
}

const KNOWN_OPERATION_MASK: u32 = OperationScope::FundEscrow as u32
    | OperationScope::ConfirmDelivery as u32
    | OperationScope::SubmitReview as u32
    | OperationScope::RaiseDispute as u32;

/// Validates a mask supplied when an owner grants a session key.
pub(crate) fn validate_granted_scopes(granted_scopes: u32) -> Result<(), PermissionError> {
    if granted_scopes == OperationScope::AllOperations as u32
        || (granted_scopes != 0 && granted_scopes & !KNOWN_OPERATION_MASK == 0)
    {
        Ok(())
    } else {
        Err(PermissionError::InvalidParam)
    }
}

/// Checks that every bit requested by an operation is present in the grant.
pub(crate) fn validate_operation_scope(
    granted_scopes: u32,
    requested_op: OperationScope,
) -> Result<(), PermissionError> {
    let requested = requested_op as u32;
    if requested == 0
        || requested & (requested - 1) != 0
        || requested & !KNOWN_OPERATION_MASK != 0
    {
        return Err(PermissionError::InvalidParam);
    }

    if granted_scopes & requested == requested {
        Ok(())
    } else {
        Err(PermissionError::UnauthorizedScope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permits_each_explicitly_granted_operation() {
        let granted =
            OperationScope::FundEscrow as u32 | OperationScope::ConfirmDelivery as u32;
        assert_eq!(
            validate_operation_scope(granted, OperationScope::FundEscrow),
            Ok(())
        );
        assert_eq!(
            validate_operation_scope(granted, OperationScope::ConfirmDelivery),
            Ok(())
        );
    }

    #[test]
    fn rejects_operations_outside_the_granted_mask() {
        assert_eq!(
            validate_operation_scope(
                OperationScope::FundEscrow as u32,
                OperationScope::RaiseDispute
            ),
            Err(PermissionError::UnauthorizedScope)
        );
    }

    #[test]
    fn validates_grant_masks_and_legacy_all_operations() {
        assert_eq!(
            validate_granted_scopes(OperationScope::AllOperations as u32),
            Ok(())
        );
        assert_eq!(validate_granted_scopes(0), Err(PermissionError::InvalidParam));
        assert_eq!(
            validate_granted_scopes(0x10),
            Err(PermissionError::InvalidParam)
        );
    }

    #[test]
    fn rejects_non_single_bit_requests() {
        assert_eq!(
            validate_operation_scope(
                OperationScope::AllOperations as u32,
                OperationScope::AllOperations
            ),
            Err(PermissionError::InvalidParam)
        );
    }
}
