//! Property tests for cross-contract value conservation (issue #547).
//!
//! Mirrors `escrow/src/value_conservation.rs` exactly so the acceptance
//! criterion (10_000 balanced iterations without violation) is verifiable
//! independently of the full escrow contract build.

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
enum EscrowError {
    ValueConservationViolation = 461,
    MathOverflow = 484,
}

#[inline(always)]
fn assert_value_conservation(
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

#[test]
fn balanced_disbursement_ok() {
    assert_eq!(assert_value_conservation(1_000, 200, 700, 100), Ok(()));
    assert_eq!(assert_value_conservation(500, 500, 0, 0), Ok(()));
    assert_eq!(assert_value_conservation(500, 0, 475, 25), Ok(()));
    assert_eq!(assert_value_conservation(0, 0, 0, 0), Ok(()));
}

#[test]
fn imbalance_is_rejected() {
    assert_eq!(
        assert_value_conservation(1_000, 200, 700, 99),
        Err(EscrowError::ValueConservationViolation)
    );
    assert_eq!(
        assert_value_conservation(1_000, 200, 700, 101),
        Err(EscrowError::ValueConservationViolation)
    );
    assert_eq!(
        assert_value_conservation(100, 0, 0, 0),
        Err(EscrowError::ValueConservationViolation)
    );
}

#[test]
fn negative_inputs_are_rejected() {
    let err = Err(EscrowError::ValueConservationViolation);
    assert_eq!(assert_value_conservation(-1, 0, 0, -1), err);
    assert_eq!(assert_value_conservation(100, -50, 150, 0), err);
    assert_eq!(assert_value_conservation(100, 0, 150, -50), err);
    assert_eq!(assert_value_conservation(100, 150, -50, 0), err);
}

#[test]
fn i128_overflow_does_not_panic() {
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

use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(10_000))]

    /// Balanced splits always conserve value.
    #[test]
    fn prop_balanced_splits_conserve(
        deposit in 0i128..=1_000_000_000_000,
        buyer_bps in 0u16..=10_000,
        fee_bps in 0u16..=1_000,
    ) {
        let buyer = deposit.saturating_mul(buyer_bps as i128) / 10_000;
        let remainder = deposit - buyer;
        let fee = remainder.saturating_mul(fee_bps as i128) / 10_000;
        let merchant = remainder - fee;

        prop_assert_eq!(
            assert_value_conservation(deposit, buyer, merchant, fee),
            Ok(())
        );
        prop_assert_eq!(buyer + merchant + fee, deposit);
    }

    /// Any non-zero perturbation of a balanced split must abort.
    #[test]
    fn prop_imbalance_aborts(
        deposit in 1i128..=1_000_000_000_000,
        buyer in 0i128..=1_000_000_000_000,
        merchant in 0i128..=1_000_000_000_000,
        fee in 0i128..=1_000_000_000_000,
        delta in 1i128..=1_000,
    ) {
        let fee_bal = deposit / 100;
        let merchant_bal = deposit / 2;
        let buyer_bal = deposit - merchant_bal - fee_bal;
        prop_assume!(buyer_bal >= 0);

        prop_assert_eq!(
            assert_value_conservation(deposit, buyer_bal, merchant_bal, fee_bal),
            Ok(())
        );

        let perturbed_fee = fee_bal.saturating_add(delta);
        prop_assume!(buyer_bal + merchant_bal + perturbed_fee != deposit);
        prop_assert_eq!(
            assert_value_conservation(deposit, buyer_bal, merchant_bal, perturbed_fee),
            Err(EscrowError::ValueConservationViolation)
        );

        prop_assume!(
            buyer
                .checked_add(merchant)
                .and_then(|v| v.checked_add(fee))
                != Some(deposit)
        );
        prop_assert_eq!(
            assert_value_conservation(deposit, buyer, merchant, fee),
            Err(EscrowError::ValueConservationViolation)
        );
    }

    /// Terminal release shape: buyer = 0, merchant + fee = deposit.
    #[test]
    fn prop_release_terminal_shape(
        deposit in 0i128..=1_000_000_000_000,
        fee_bps in 0u16..=1_000,
    ) {
        let fee = deposit.saturating_mul(fee_bps as i128) / 10_000;
        let merchant = deposit - fee;
        prop_assert_eq!(
            assert_value_conservation(deposit, 0, merchant, fee),
            Ok(())
        );
    }

    /// Terminal / partial refund shape: buyer = amount, merchant = 0, fee = 0.
    #[test]
    fn prop_refund_terminal_shape(deposit in 0i128..=1_000_000_000_000) {
        prop_assert_eq!(
            assert_value_conservation(deposit, deposit, 0, 0),
            Ok(())
        );
    }

    /// Any negative leg is rejected, even when the legs still sum to deposit.
    #[test]
    fn prop_negative_leg_rejected(
        deposit in 0i128..=1_000_000_000_000,
        neg in 1i128..=1_000_000_000_000,
        leg in 0usize..3,
    ) {
        let (b, m, f) = match leg {
            0 => (-neg, deposit + neg, 0),
            1 => (deposit + neg, -neg, 0),
            _ => (deposit + neg, 0, -neg),
        };
        prop_assert_eq!(
            assert_value_conservation(deposit, b, m, f),
            Err(EscrowError::ValueConservationViolation)
        );
    }

    /// Sums past `i128::MAX` return a typed error instead of panicking.
    #[test]
    fn prop_overflow_is_typed_error(
        a in (i128::MAX / 2)..=i128::MAX,
        b in (i128::MAX / 2 + 2)..=i128::MAX,
        c in 0i128..=i128::MAX,
    ) {
        prop_assert_eq!(
            assert_value_conservation(i128::MAX, a, b, c),
            Err(EscrowError::MathOverflow)
        );
    }
}
