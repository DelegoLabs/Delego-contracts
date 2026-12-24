use crate::*;
use soroban_sdk::{
    testutils::{storage::Persistent as _, Address as _, Ledger as _},
    token::{Client as TokenClient, StellarAssetClient},
    Address, BytesN, Env,
};

/// 50 USDC in stroops: the minimum fraud-report bond.
const BOND: i128 = 500_000_000;

struct Setup {
    env: Env,
    admin: Address,
    client: ReputationContractClient<'static>,
    token: TokenClient<'static>,
    token_admin: StellarAssetClient<'static>,
}

fn config() -> ReputationConfig {
    ReputationConfig {
        decay_window_seconds: 2_592_000,
        min_transactions_threshold: 5,
        dispute_penalty_bps: 1_000,
        freeze_threshold_flags: 3,
    }
}

/// Contract plus a Stellar asset configured as the fraud bond token.
fn setup() -> Setup {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let contract_id = env.register(ReputationContract, (admin.clone(), config()));
    let client = ReputationContractClient::new(&env, &contract_id);

    let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
    let token = TokenClient::new(&env, &sac.address());
    let token_admin = StellarAssetClient::new(&env, &sac.address());
    client.set_fraud_bond_token(&admin, &sac.address());

    Setup {
        env,
        admin,
        client,
        token,
        token_admin,
    }
}

/// A reporter funded with `amount` bond tokens.
fn funded_reporter(s: &Setup, amount: i128) -> Address {
    let reporter = Address::generate(&s.env);
    s.token_admin.mint(&reporter, &amount);
    reporter
}

fn evidence(env: &Env, byte: u8) -> BytesN<32> {
    BytesN::<32>::from_array(env, &[byte; 32])
}

#[test]
fn test_file_fraud_report_success() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);
    let evidence_hash = evidence(&s.env, 7);

    let report_id = s
        .client
        .file_fraud_report(&reporter, &target, &evidence_hash, &BOND);

    assert_eq!(report_id, 0); // First report gets id 0

    let report = s
        .client
        .get_fraud_report(&report_id)
        .expect("Should retrieve fraud report");

    assert_eq!(report.report_id, report_id);
    assert_eq!(report.reporter, reporter);
    assert_eq!(report.target_entity, target);
    assert_eq!(report.evidence_hash, evidence_hash);
    assert_eq!(report.staked_bond_stroops, BOND);
    assert_eq!(report.status, symbol_short!("filed"));
}

#[test]
fn test_file_fraud_report_insufficient_bond() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);

    let insufficient_bond = 100_000_000i128; // Less than 50 USDC
    let result = s.client.try_file_fraud_report(
        &reporter,
        &target,
        &evidence(&s.env, 7),
        &insufficient_bond,
    );

    assert_eq!(result, Err(Ok(ReputationError::InvalidFraudBond)));
    assert_eq!(s.token.balance(&reporter), BOND);
}

// --- Bond escrow ---

#[test]
fn test_file_fraud_report_escrows_bond_in_contract() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND * 2);
    let target = Address::generate(&s.env);

    s.client
        .file_fraud_report(&reporter, &target, &evidence(&s.env, 7), &BOND);

    assert_eq!(s.token.balance(&reporter), BOND);
    assert_eq!(s.token.balance(&s.client.address), BOND);
}

#[test]
fn test_file_fraud_report_without_bond_token_is_rejected() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(ReputationContract, (admin, config()));
    let client = ReputationContractClient::new(&env, &contract_id);

    let result = client.try_file_fraud_report(
        &Address::generate(&env),
        &Address::generate(&env),
        &evidence(&env, 7),
        &BOND,
    );

    assert_eq!(result, Err(Ok(ReputationError::NotInitialized)));
    assert_eq!(client.get_fraud_report(&0), None);
}

#[test]
fn test_file_fraud_report_with_unfunded_reporter_writes_nothing() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND - 1);
    let target = Address::generate(&s.env);

    let result = s
        .client
        .try_file_fraud_report(&reporter, &target, &evidence(&s.env, 7), &BOND);

    assert!(result.is_err());
    assert_eq!(s.client.get_fraud_report(&0), None);
    assert_eq!(
        s.client.get_fraud_reports_by_target(&target, &0, &10).len(),
        0
    );
}

#[test]
fn test_set_fraud_bond_token_is_admin_only() {
    let s = setup();
    let stranger = Address::generate(&s.env);

    let result = s
        .client
        .try_set_fraud_bond_token(&stranger, &Address::generate(&s.env));

    assert_eq!(result, Err(Ok(ReputationError::Unauthorized)));
    assert_eq!(
        s.client.get_fraud_bond_token(),
        Some(s.token.address.clone())
    );
}

// --- Settlement ---

#[test]
fn test_resolve_fraud_report_valid_refunds_bond() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);
    let report_id = s
        .client
        .file_fraud_report(&reporter, &target, &evidence(&s.env, 7), &BOND);
    assert_eq!(s.token.balance(&reporter), 0);

    let resolved = s.client.resolve_fraud_report(&s.admin, &report_id, &true);

    assert_eq!(resolved.status, symbol_short!("valid"));
    assert!(resolved.resolved_at.is_some());
    assert_eq!(s.token.balance(&reporter), BOND);
    assert_eq!(s.token.balance(&s.client.address), 0);
}

#[test]
fn test_resolve_fraud_report_invalid_slashes_bond() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);
    let report_id = s
        .client
        .file_fraud_report(&reporter, &target, &evidence(&s.env, 7), &BOND);

    let resolved = s.client.resolve_fraud_report(&s.admin, &report_id, &false);

    assert_eq!(resolved.status, symbol_short!("invld"));
    assert!(resolved.resolved_at.is_some());
    // The bond is forfeited: it stays in the contract.
    assert_eq!(s.token.balance(&reporter), 0);
    assert_eq!(s.token.balance(&s.client.address), BOND);
}

#[test]
fn test_resolved_fraud_report_cannot_be_settled_twice() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);
    let report_id = s
        .client
        .file_fraud_report(&reporter, &target, &evidence(&s.env, 7), &BOND);
    s.client.resolve_fraud_report(&s.admin, &report_id, &true);

    let again = s
        .client
        .try_resolve_fraud_report(&s.admin, &report_id, &true);

    assert_eq!(again, Err(Ok(ReputationError::InvalidReportStatus)));
    assert_eq!(s.token.balance(&reporter), BOND);
}

#[test]
fn test_bond_is_settled_in_the_token_it_was_escrowed_in() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);
    let report_id = s
        .client
        .file_fraud_report(&reporter, &target, &evidence(&s.env, 7), &BOND);

    // Switching the bond token later must not change how this report settles.
    let other = s
        .env
        .register_stellar_asset_contract_v2(Address::generate(&s.env));
    s.client.set_fraud_bond_token(&s.admin, &other.address());

    s.client.resolve_fraud_report(&s.admin, &report_id, &true);

    assert_eq!(s.token.balance(&reporter), BOND);
    assert_eq!(TokenClient::new(&s.env, &other.address()).balance(&reporter), 0);
}

#[test]
fn test_legacy_report_without_escrow_resolves_without_transfer() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);
    let report_id = s
        .client
        .file_fraud_report(&reporter, &target, &evidence(&s.env, 7), &BOND);
    // Simulate a report filed before bonds were escrowed.
    s.env.as_contract(&s.client.address, || {
        s.env
            .storage()
            .persistent()
            .remove(&FraudBondKey::FraudBondEscrow(report_id));
    });

    let resolved = s.client.resolve_fraud_report(&s.admin, &report_id, &true);

    assert_eq!(resolved.status, symbol_short!("valid"));
    assert_eq!(s.token.balance(&reporter), 0);
    assert_eq!(s.token.balance(&s.client.address), BOND);
}

// --- Self-report guard ---

#[test]
fn test_self_report_is_rejected() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);

    let result = s
        .client
        .try_file_fraud_report(&reporter, &reporter, &evidence(&s.env, 7), &BOND);

    assert_eq!(result, Err(Ok(ReputationError::InvalidParam)));
    assert_eq!(s.token.balance(&reporter), BOND);
    assert_eq!(s.client.get_fraud_report(&0), None);
}

// --- TTL ---

#[test]
fn test_resolve_fraud_report_extends_report_ttl() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);
    let report_id = s
        .client
        .file_fraud_report(&reporter, &target, &evidence(&s.env, 7), &BOND);

    s.env.as_contract(&s.client.address, || {
        s.env.storage().instance().extend_ttl(1_000_000, 1_000_000);
    });
    let ttl = |s: &Setup| {
        s.env.as_contract(&s.client.address, || {
            s.env
                .storage()
                .persistent()
                .get_ttl(&DataKey::FraudReport(report_id))
        })
    };
    let initial = ttl(&s);
    let jump = initial - crate::PERSISTENT_BUMP_THRESHOLD + 1;
    s.env.ledger().with_mut(|li| li.sequence_number += jump);
    let before = ttl(&s);

    s.client.resolve_fraud_report(&s.admin, &report_id, &false);

    let after = ttl(&s);
    assert!(after > before);
    assert!(after >= crate::PERSISTENT_BUMP_AMOUNT);
}

// --- Pagination ---

#[test]
fn test_get_fraud_reports_by_target() {
    let s = setup();
    let reporter1 = funded_reporter(&s, BOND);
    let reporter2 = funded_reporter(&s, BOND);
    let target = Address::generate(&s.env);

    s.client
        .file_fraud_report(&reporter1, &target, &evidence(&s.env, 1), &BOND);
    s.client
        .file_fraud_report(&reporter2, &target, &evidence(&s.env, 2), &BOND);

    let reports = s.client.get_fraud_reports_by_target(&target, &0, &10);

    assert_eq!(reports.len(), 2);
}

#[test]
fn test_get_fraud_reports_by_target_clamps_limit() {
    let s = setup();
    let target = Address::generate(&s.env);
    let total = MAX_PAGE_LIMIT + 5;
    let reporter = funded_reporter(&s, BOND * total as i128);
    for i in 0..total {
        s.client
            .file_fraud_report(&reporter, &target, &evidence(&s.env, i as u8), &BOND);
    }

    let first = s
        .client
        .get_fraud_reports_by_target(&target, &0, &u32::MAX);
    assert_eq!(first.len(), MAX_PAGE_LIMIT);
    assert_eq!(first.get(0).unwrap().report_id, 0);

    let rest = s
        .client
        .get_fraud_reports_by_target(&target, &MAX_PAGE_LIMIT, &u32::MAX);
    assert_eq!(rest.len(), 5);
    assert_eq!(rest.get(0).unwrap().report_id, MAX_PAGE_LIMIT as u64);
}

#[test]
fn test_fraud_report_unique_ids() {
    let s = setup();
    let reporter = funded_reporter(&s, BOND * 2);
    let target1 = Address::generate(&s.env);
    let target2 = Address::generate(&s.env);

    let id1 = s
        .client
        .file_fraud_report(&reporter, &target1, &evidence(&s.env, 1), &BOND);
    let id2 = s
        .client
        .file_fraud_report(&reporter, &target2, &evidence(&s.env, 2), &BOND);

    // Each report should have unique ID
    assert_ne!(id1, id2);
    assert_eq!(id1, 0);
    assert_eq!(id2, 1);
}
