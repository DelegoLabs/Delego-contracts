#![cfg(test)]

use crate::*;
use soroban_sdk::{
    testutils::Address as _,
    token::{Client as TokenClient, StellarAssetClient},
    Address, BytesN, Env,
};

fn setup_env() -> (
    Env,
    ReputationContractClient<'static>,
    Address,
    Address,
    Address,
    Address,
    Address,
    TokenClient<'static>,
    StellarAssetClient<'static>,
) {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let merchant = Address::generate(&env);
    let reviewer = Address::generate(&env);
    let reporter = Address::generate(&env);

    let config = ReputationConfig {
        decay_window_seconds: 2_592_000,
        min_transactions_threshold: 1,
        dispute_penalty_bps: 1_000,
        freeze_threshold_flags: 3,
    };

    let contract_id = env.register(ReputationContract, (admin.clone(), config));
    let client = ReputationContractClient::new(&env, &contract_id);

    let token_admin = Address::generate(&env);
    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_addr = sac.address();
    let token_client = TokenClient::new(&env, &token_addr);
    let token_sac = StellarAssetClient::new(&env, &token_addr);

    client.set_flag_bond_token(&admin, &token_addr);
    token_sac.mint(&reporter, &1_000_000_000);
    // Fund contract bounty reserve so upheld bond + bounty claims can settle
    token_sac.mint(&contract_id, &1_000_000_000);

    (
        env,
        client,
        admin,
        merchant,
        reviewer,
        reporter,
        contract_id,
        token_client,
        token_sac,
    )
}

fn record_review(
    env: &Env,
    client: &ReputationContractClient<'_>,
    reviewer: &Address,
    merchant: &Address,
    review_id: u64,
    rating: u32,
) {
    let content_hash = BytesN::<32>::from_array(env, &[9u8; 32]);
    client.record_review(
        reviewer,
        merchant,
        &review_id,
        &rating,
        &content_hash,
        &false,
    )
}

#[test]
fn test_flag_review_success() {
    let (env, client, _admin, merchant, reviewer, reporter, contract_id, token_client, _sac) =
        setup_env();

    let review_id = 100u64;
    // Use standardized rating scale: 20-100 (1.0-5.0 stars), 80 = 4.0 stars
    record_review(&env, &client, &reviewer, &merchant, review_id, 80);

    let reporter_before = token_client.balance(&reporter);
    let contract_before = token_client.balance(&contract_id);
    let bond = 100_000_000i128; // 10 USDC
    let flagged = client.flag_review(&reporter, &review_id, &bond);
    assert!(flagged);

    // Bond tokens must be escrowed in the contract
    assert_eq!(token_client.balance(&reporter), reporter_before - bond);
    assert_eq!(token_client.balance(&contract_id), contract_before + bond);

    // Retrieve flag record
    let flag = client.get_review_flag(&1).expect("Flag should exist");
    assert_eq!(flag.flag_id, 1);
    assert_eq!(flag.reporter, reporter);
    assert_eq!(flag.review_id, review_id);
    assert_eq!(flag.bond_amount, bond);
    assert_eq!(flag.status, ReviewFlagStatus::Pending);
    assert_eq!(flag.resolved_at, None);
    assert_eq!(flag.arbiter, None);

    // Review should still exist while pending
    assert!(!client.is_review_removed(&review_id));
}

#[test]
fn test_flag_review_insufficient_bond() {
    let (env, client, _admin, merchant, reviewer, reporter, _cid, _tc, _sac) = setup_env();

    let review_id = 101u64;
    // Use standardized rating scale: 20-100 (1.0-5.0 stars), 100 = 5.0 stars
    record_review(&env, &client, &reviewer, &merchant, review_id, 100);

    let insufficient_bond = 50_000_000i128; // Less than MIN_FLAG_BOND
    let result = client.try_flag_review(&reporter, &review_id, &insufficient_bond);
    assert_eq!(result, Err(Ok(ReputationError::InvalidFraudBond)));
}

#[test]
fn test_flag_review_nonexistent() {
    let (_env, client, _admin, _merchant, _reviewer, reporter, _cid, _tc, _sac) = setup_env();

    let nonexistent_review_id = 9999u64;
    let bond = 100_000_000i128;
    let result = client.try_flag_review(&reporter, &nonexistent_review_id, &bond);
    assert_eq!(result, Err(Ok(ReputationError::ReviewNotFound)));
}

#[test]
fn test_flag_review_already_flagged_by_same_reporter() {
    let (env, client, _admin, merchant, reviewer, reporter, _cid, _tc, _sac) = setup_env();

    let review_id = 102u64;
    // Use standardized rating scale: 20-100 (1.0-5.0 stars), 60 = 3.0 stars
    record_review(&env, &client, &reviewer, &merchant, review_id, 60);

    let bond = 100_000_000i128;
    client.flag_review(&reporter, &review_id, &bond);

    // Second flag by same reporter while pending must fail
    let result = client.try_flag_review(&reporter, &review_id, &bond);
    assert_eq!(result, Err(Ok(ReputationError::AlreadyFlagged)));
}

#[test]
fn test_resolve_review_flag_upheld_removes_review_and_rewards_reporter() {
    let (env, client, admin, merchant, reviewer, reporter, contract_id, token_client, token_sac) =
        setup_env();

    let review_id = 103u64;
    // Use standardized rating scale: 20-100 (1.0-5.0 stars), 20 = 1.0 star
    record_review(&env, &client, &reviewer, &merchant, review_id, 20);

    let reporter_before = token_client.balance(&reporter);
    let bond = 100_000_000i128;
    client.flag_review(&reporter, &review_id, &bond);

    // Arbiter resolves flag as upheld (true)
    let resolved = client.resolve_review_flag(&admin, &1, &true);
    assert!(resolved);

    // Verify flag status is Upheld
    let flag = client.get_review_flag(&1).unwrap();
    assert_eq!(flag.status, ReviewFlagStatus::Upheld);
    assert_eq!(flag.arbiter, Some(admin));
    assert!(flag.resolved_at.is_some());
    let expected_bounty = (bond * FLAG_BOUNTY_BPS) / (BPS_SCALE as i128); // 10% = 10_000_000
    assert_eq!(flag.bounty_amount, expected_bounty);

    // Verify fraudulent review was removed
    assert!(client.is_review_removed(&review_id));

    // Verify reporter was credited (bond refunded + bounty)
    let reward = client.get_reporter_reward(&reporter);
    assert_eq!(reward, bond + expected_bounty);

    // Reporter claims reward and receives escrowed bond + bounty
    let contract_before_claim = token_client.balance(&contract_id);
    let claimed = client.claim_reporter_reward(&reporter);
    assert_eq!(claimed, bond + expected_bounty);
    assert_eq!(client.get_reporter_reward(&reporter), 0);
    assert_eq!(
        token_client.balance(&reporter),
        reporter_before + expected_bounty
    );
    assert_eq!(
        token_client.balance(&contract_id),
        contract_before_claim - (bond + expected_bounty)
    );

    // Second claim must fail
    let second_claim = client.try_claim_reporter_reward(&reporter);
    assert_eq!(second_claim, Err(Ok(ReputationError::InvalidParam)));

    // Cannot re-flag a removed review
    let other_reporter = Address::generate(&env);
    token_sac.mint(&other_reporter, &bond);
    let reflag_result = client.try_flag_review(&other_reporter, &review_id, &bond);
    assert_eq!(reflag_result, Err(Ok(ReputationError::ReviewNotFound)));
}

#[test]
fn test_resolve_review_flag_frivolous_slashes_bond_and_keeps_review() {
    let (env, client, admin, merchant, reviewer, reporter, contract_id, token_client, _sac) =
        setup_env();

    let review_id = 104u64;
    // Use standardized rating scale: 20-100 (1.0-5.0 stars), 100 = 5.0 stars
    record_review(&env, &client, &reviewer, &merchant, review_id, 100);

    let contract_before = token_client.balance(&contract_id);
    let bond = 100_000_000i128;
    client.flag_review(&reporter, &review_id, &bond);

    // Arbiter resolves flag as frivolous/rejected (false)
    let resolved = client.resolve_review_flag(&admin, &1, &false);
    assert!(resolved);

    // Verify flag status is Frivolous
    let flag = client.get_review_flag(&1).unwrap();
    assert_eq!(flag.status, ReviewFlagStatus::Frivolous);
    assert_eq!(flag.bounty_amount, 0);

    // Review must NOT be removed
    assert!(!client.is_review_removed(&review_id));

    // Reporter received 0 reward
    let reward = client.get_reporter_reward(&reporter);
    assert_eq!(reward, 0);

    // Slashed bond pool increased by the full bond and tokens remain in contract
    let slashed = client.get_total_slashed_bonds();
    assert_eq!(slashed, bond);
    assert_eq!(token_client.balance(&contract_id), contract_before + bond);
}

#[test]
fn test_resolve_review_flag_unauthorized() {
    let (env, client, _admin, merchant, reviewer, reporter, _cid, _tc, _sac) = setup_env();

    let review_id = 105u64;
    // Use standardized rating scale: 20-100 (1.0-5.0 stars), 100 = 5.0 stars
    record_review(&env, &client, &reviewer, &merchant, review_id, 100);

    let bond = 100_000_000i128;
    client.flag_review(&reporter, &review_id, &bond);

    let unauthorized_caller = Address::generate(&env);
    let result = client.try_resolve_review_flag(&unauthorized_caller, &1, &true);
    assert_eq!(result, Err(Ok(ReputationError::Unauthorized)));
}

#[test]
fn test_resolve_review_flag_already_resolved() {
    let (env, client, admin, merchant, reviewer, reporter, _cid, _tc, _sac) = setup_env();

    let review_id = 106u64;
    // Use standardized rating scale: 20-100 (1.0-5.0 stars), 100 = 5.0 stars
    record_review(&env, &client, &reviewer, &merchant, review_id, 100);

    let bond = 100_000_000i128;
    client.flag_review(&reporter, &review_id, &bond);

    client.resolve_review_flag(&admin, &1, &true);

    // Second resolution must fail
    let result = client.try_resolve_review_flag(&admin, &1, &false);
    assert_eq!(result, Err(Ok(ReputationError::FlagAlreadyResolved)));
}

#[test]
fn test_resolve_review_flag_nonexistent() {
    let (_env, client, admin, _merchant, _reviewer, _reporter, _cid, _tc, _sac) = setup_env();

    let result = client.try_resolve_review_flag(&admin, &9999, &true);
    assert_eq!(result, Err(Ok(ReputationError::FlagNotFound)));
}

#[test]
fn test_flag_reporting_via_trait() {
    let (env, client, admin, merchant, reviewer, reporter, _cid, _tc, _sac) = setup_env();

    let review_id = 107u64;
    // Use standardized rating scale: 20-100 (1.0-5.0 stars), 40 = 2.0 stars
    record_review(&env, &client, &reviewer, &merchant, review_id, 40);

    let bond = 100_000_000i128;
    let flagged = client.flag_review(&reporter, &review_id, &bond);
    assert!(flagged);

    let resolved = client.resolve_review_flag(&admin, &1, &true);
    assert!(resolved);
}

#[test]
fn test_flag_review_requires_bond_token_configured() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let merchant = Address::generate(&env);
    let reviewer = Address::generate(&env);
    let reporter = Address::generate(&env);
    let config = ReputationConfig {
        decay_window_seconds: 2_592_000,
        min_transactions_threshold: 1,
        dispute_penalty_bps: 1_000,
        freeze_threshold_flags: 3,
    };
    let contract_id = env.register(ReputationContract, (admin, config));
    let client = ReputationContractClient::new(&env, &contract_id);

    record_review(&env, &client, &reviewer, &merchant, 200, 80);
    let result = client.try_flag_review(&reporter, &200, &MIN_FLAG_BOND);
    assert_eq!(result, Err(Ok(ReputationError::NotInitialized)));
}

#[test]
fn test_upheld_flag_recomputes_merchant_score() {
    let (env, client, admin, merchant, reviewer, reporter, _cid, _tc, _sac) = setup_env();
    let reviewer2 = Address::generate(&env);

    // Record two released transactions and rate them: one good (100), one fraudulent bad (20)
    client.record_transaction(
        &admin,
        &1u64,
        &merchant,
        &reviewer,
        &1_000_000,
        &TransactionOutcome::Released,
    );
    client.rate_entity(&reviewer, &1u64, &merchant, &100);

    client.record_transaction(
        &admin,
        &2u64,
        &merchant,
        &reviewer2,
        &1_000_000,
        &TransactionOutcome::Released,
    );
    client.rate_entity(&reviewer2, &2u64, &merchant, &20);

    let score_before = client.get_reputation(&merchant).avg_rating;
    assert_eq!(score_before, 60);

    client.flag_review(&reporter, &2u64, &MIN_FLAG_BOND);
    client.resolve_review_flag(&admin, &1, &true);

    // Removing the fraudulent 20 rating immediately recomputes avg_rating to 100
    let score_after = client.get_reputation(&merchant).avg_rating;
    assert_eq!(score_after, 100);
}
