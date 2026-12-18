//! Cross-contract value conservation invariant (issue #547).
//!
//! Guarantees that every terminal disbursement splits the escrowed principal
//! exactly across buyer refund, merchant payout, and platform fee — so
//! reentrancy or accounting bugs cannot mint or drain tokens.

use crate::EscrowError;

/// Assert that disbursements conserve the deposited principal exactly.
///
/// `initial_deposit` must equal
/// `buyer_disbursement + merchant_disbursement + fee_disbursement`.
///
/// Every input must be non-negative: a negative disbursement could otherwise
/// offset an over-disbursement elsewhere and still balance. The sum is
/// computed with checked arithmetic so huge `i128` inputs return a typed
/// error instead of panicking.
///
/// * Any negative input or imbalance -> [`EscrowError::ValueConservationViolation`].
/// * `i128` overflow while summing -> [`EscrowError::MathOverflow`].
#[inline(always)]
pub fn assert_value_conservation(
    initial_deposit: i128,
    buyer_disbursement: i128,
    merchant_disbursement: i128,
    fee_disbursement: i128,
) -> Result<(), EscrowError> {
    if initial_deposit < 0
        || buyer_disbursement < 0
        || merchant_disbursement < 0
        || fee_disbursement < 0
    {
        return Err(EscrowError::ValueConservationViolation);
    }
    let total = buyer_disbursement
        .checked_add(merchant_disbursement)
        .and_then(|sum| sum.checked_add(fee_disbursement))
        .ok_or(EscrowError::MathOverflow)?;
    if initial_deposit != total {
        return Err(EscrowError::ValueConservationViolation);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_inputs_are_rejected() {
        let err = Err(EscrowError::ValueConservationViolation);
        assert_eq!(assert_value_conservation(-1, 0, 0, -1), err);
        // A negative buyer leg must not offset an over-paid merchant leg.
        assert_eq!(assert_value_conservation(100, -50, 150, 0), err);
        assert_eq!(assert_value_conservation(100, 0, 150, -50), err);
        assert_eq!(assert_value_conservation(100, 150, -50, 0), err);
    }

    #[test]
    fn overflow_returns_typed_error() {
        assert_eq!(
            assert_value_conservation(i128::MAX, i128::MAX, 1, 0),
            Err(EscrowError::MathOverflow)
        );
        assert_eq!(
            assert_value_conservation(i128::MAX, 1, 1, i128::MAX),
            Err(EscrowError::MathOverflow)
        );
        assert_eq!(assert_value_conservation(i128::MAX, i128::MAX, 0, 0), Ok(()));
    }
}
