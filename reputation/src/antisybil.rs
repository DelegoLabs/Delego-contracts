//! Anti-Sybil reviewer weight evaluation and escrow order cross-referencing.
//!
//! Sybil rings create disposable buyer accounts to leave fake 5-star reviews.
//! Reviews from accounts younger than 30 days or with fewer than 3 completed escrows
//! must be discounted by 80% (20% weight).

use soroban_sdk::{contracttype, vec, Address, Env, IntoVal, InvokeError, Symbol};

use crate::EscrowRecordMirror;

pub const SYBIL_MIN_COMPLETED_ORDERS: u32 = 3;
pub const SYBIL_DISCOUNTED_WEIGHT_BPS: u32 = 2_000; // 20% weight (80% discount)
pub const SYBIL_MAX_SCAN_PAGES: u32 = 10;

/// Calculates the reviewer weight based on account age (in ledgers) and completed orders count.
///
/// Weight allocation:
/// - Established accounts (> 30 days old (~432,000 ledgers) AND >= 3 completed orders): 100% weight (10000 bps)
/// - New accounts (< 30 days old OR < 3 completed orders): 20% weight (2000 bps) - 80% discount
pub fn calculate_reviewer_weight(account_age_ledgers: u32, completed_orders: u32) -> u32 {
    const LEDGERS_PER_DAY: u32 = 14_400; // ~10 second blocks
    const DAYS_30: u32 = 30 * LEDGERS_PER_DAY; // ~432,000 ledgers
    const FULL_WEIGHT_BPS: u32 = 10_000;
    
    // Established: both conditions must be met
    if account_age_ledgers >= DAYS_30 && completed_orders >= SYBIL_MIN_COMPLETED_ORDERS {
        FULL_WEIGHT_BPS // 100% weight
    } else {
        SYBIL_DISCOUNTED_WEIGHT_BPS // 20% weight (80% discount)
    }
}

/// Paginated page of escrow records mirrored from the escrow contract.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EscrowListPageMirror {
    /// Escrow records contained in this page.
    pub items: soroban_sdk::Vec<EscrowRecordMirror>,
    /// Total number of escrow records available.
    pub total: u32,
    /// Offset to pass to fetch the next page, if any.
    pub next_offset: Option<u32>,
}

/// Cross-references a buyer's completed escrow order count from the escrow contract.
///
/// Queries `list_escrows_by_buyer` on the escrow contract across pages, counting how many
/// escrows are completed (released). Caps pagination at SYBIL_MAX_SCAN_PAGES to prevent
/// CPU/footprint exhaustion.
pub fn get_buyer_completed_orders(
    env: &Env,
    escrow_contract: &Address,
    buyer: &Address,
) -> Result<u32, InvokeError> {
    let mut completed_count: u32 = 0;
    let mut offset: u32 = 0;
    let page_limit: u32 = 50;
    let mut pages_scanned: u32 = 0;

    loop {
        // Cap pagination to prevent exhaustion
        if pages_scanned >= SYBIL_MAX_SCAN_PAGES {
            break;
        }

        let args = vec![
            env,
            buyer.into_val(env),
            offset.into_val(env),
            page_limit.into_val(env),
        ];

        let call_result = env.try_invoke_contract::<EscrowListPageMirror, InvokeError>(
            escrow_contract,
            &Symbol::new(env, "list_escrows_by_buyer"),
            args,
        );
        let page: EscrowListPageMirror = match call_result {
            Ok(Ok(p)) => p,
            _ => return Err(InvokeError::Contract(0)),
        };

        for record in page.items.iter() {
            if record.status == crate::EscrowStatusMirror::Released {
                completed_count = completed_count.saturating_add(1);
            }
        }

        // Early exit once we have enough completed orders to establish status
        if completed_count >= SYBIL_MIN_COMPLETED_ORDERS {
            break;
        }

        match page.next_offset {
            Some(next) if next > offset => {
                offset = next;
                pages_scanned = pages_scanned.saturating_add(1);
            }
            _ => break,
        }
    }

    Ok(completed_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calculate_reviewer_weight() {
        const LEDGERS_PER_DAY: u32 = 14_400;
        const DAYS_30: u32 = 30 * LEDGERS_PER_DAY; // ~432,000 ledgers
        
        // Brand new account: young age (< 30 days) or insufficient orders -> 20% weight
        assert_eq!(calculate_reviewer_weight(0, 0), SYBIL_DISCOUNTED_WEIGHT_BPS);
        assert_eq!(calculate_reviewer_weight(100_000, 1), SYBIL_DISCOUNTED_WEIGHT_BPS);
        assert_eq!(calculate_reviewer_weight(DAYS_30 - 1, 2), SYBIL_DISCOUNTED_WEIGHT_BPS);

        // Account with >= 3 orders but young age -> 20% weight (80% discount)
        assert_eq!(calculate_reviewer_weight(DAYS_30 - 1, 3), SYBIL_DISCOUNTED_WEIGHT_BPS);
        assert_eq!(calculate_reviewer_weight(100_000, 10), SYBIL_DISCOUNTED_WEIGHT_BPS);

        // Old account (>= 30 days) but fewer than 3 orders -> 20% weight (80% discount)
        assert_eq!(calculate_reviewer_weight(DAYS_30, 0), SYBIL_DISCOUNTED_WEIGHT_BPS);
        assert_eq!(calculate_reviewer_weight(DAYS_30, 2), SYBIL_DISCOUNTED_WEIGHT_BPS);

        // Established account: >= 30 days AND >= 3 completed orders -> 100% weight
        assert_eq!(calculate_reviewer_weight(DAYS_30, 3), 10_000);
        assert_eq!(calculate_reviewer_weight(DAYS_30 + 1, 3), 10_000);
        assert_eq!(calculate_reviewer_weight(1_000_000, 10), 10_000);
    }
}
