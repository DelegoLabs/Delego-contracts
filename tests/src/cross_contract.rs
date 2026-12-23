#![cfg(test)]

use delego_delegation_registry::DelegationError;
use delego_escrow::{
    BatchDepositParams, EscrowConfig, EscrowContract, EscrowContractClient, EscrowError,
    EscrowStatus,
};
use delego_marketplace::MarketplaceError;
use delego_permissions::{
    PermissionError, PermissionStatus, PermissionsContract, PermissionsContractClient,
    RelayedSpendMessage,
};
use delego_reputation::{
    ReputationConfig, ReputationContract, ReputationContractClient, ReputationError,
    TransactionOutcome,
};
use delego_tests::fixtures::create_mock_token_contract;
use ed25519_dalek::{Signer, SigningKey};
use proptest::prelude::*;
use soroban_sdk::{
    testutils::Address as _, testutils::Ledger as _, Address, BytesN, Env, InvokeError, Vec,
};

/// Deterministic test keypair plus its raw ed25519 public key bytes, mirroring
/// `permissions::integration_tests::test_keypair`.
fn test_keypair(env: &Env, seed: u8) -> (SigningKey, BytesN<32>) {
    let signing_key = SigningKey::from_bytes(&[seed; 32]);
    let public_key = BytesN::from_array(env, &signing_key.verifying_key().to_bytes());
    (signing_key, public_key)
}

/// Sign a `RelayedSpendMessage` over the versioned, domain-separated payload
/// (`relayed_spend_signing_payload`) — the exact bytes
/// `execute_spend_via_relayer` re-derives and verifies (issue #690).
fn sign_relayed_spend(
    env: &Env,
    permissions_contract_id: &Address,
    signing_key: &SigningKey,
    message: RelayedSpendMessage,
) -> BytesN<64> {
    let message_bytes = env.as_contract(permissions_contract_id, || {
        delego_permissions::relayed_spend_signing_payload(env, &message)
    });
    let len = message_bytes.len() as usize;
    let mut buf = [0u8; 512];
    message_bytes.copy_into_slice(&mut buf[..len]);
    let signature = signing_key.sign(&buf[..len]);
    BytesN::from_array(env, &signature.to_bytes())
}

struct TestEnv {
    env: Env,
    _admin: Address,
    buyer: Address,
    seller: Address,
    agent: Address,
    treasury: Address,
    token_contract_id: Address,
    escrow_contract_id: Address,
    permissions_contract_id: Address,
}

impl TestEnv {
    fn setup() -> Self {
        Self::setup_with_fee(0)
    }

    /// Fee-parameterized fixture (issue #895). The zero-fee variant keeps the
    /// deterministic assertions of every other test in this suite unchanged;
    /// the randomized conservation suite deploys with a non-zero `fee_bps` so
    /// generated sequences exercise the release-fee path (treasury accrual,
    /// minimum-fee floor) instead of only fee-free settlements.
    fn setup_with_fee(fee_bps: u32) -> Self {
        let env = Env::default();
        env.ledger()
            .with_mut(|l| l.min_persistent_entry_ttl = 518_400);
        env.mock_all_auths_allowing_non_root_auth();

        let admin = Address::generate(&env);
        let buyer = Address::generate(&env);
        let seller = Address::generate(&env);
        let agent = Address::generate(&env);
        let treasury = Address::generate(&env);

        let token_admin = Address::generate(&env);
        let (token_contract_id, _token_client) = create_mock_token_contract(&env, &token_admin);
        let token_admin_client =
            soroban_sdk::token::StellarAssetClient::new(&env, &token_contract_id);
        token_admin_client.mint(&buyer, &10000);

        let min_amount = 100i128;
        let max_amount = 10000i128;

        let config = EscrowConfig {
            admin: admin.clone(),
            fee_bps, // parameterized; 0 keeps legacy assertions intact
            treasury: treasury.clone(),
            min_amount,
            max_amount,
            min_fee_floor_stroops: 0,
            max_fee_ceiling_stroops: 0,
        };
        let escrow_contract_id = env.register(EscrowContract, (config,));
        let permissions_contract_id = env.register(PermissionsContract, ());

        let escrow_client = EscrowContractClient::new(&env, &escrow_contract_id);
        escrow_client.set_security_guardian(&admin, &Address::generate(&env));
        let action = delego_escrow::AdminAction::AddToken(token_contract_id.clone());
        let id = escrow_client.queue_admin_action(&admin, &action);
        let proposal = escrow_client.get_admin_action(&id).unwrap();
        env.ledger().with_mut(|ledger| {
            ledger.sequence_number = proposal.pending.unlock_ledger;
            ledger.timestamp = proposal.unlock_timestamp;
        });
        escrow_client.execute_admin_action(&admin, &id);

        // Grant the admin the Arbitrator role (as a 1-of-1 quorum) so the
        // randomized suite can exercise `resolve_dispute_split` on disputed
        // escrows. Role-less callers are rejected with `Unauthorized`, which
        // would silently prune that whole action branch from the fuzz run.
        let mut arbiters = Vec::<Address>::new(&env);
        arbiters.push_back(admin.clone());
        escrow_client.set_quorum_config(&admin, &arbiters, &1u32);

        TestEnv {
            env,
            _admin: admin,
            buyer,
            seller,
            agent,
            treasury,
            token_contract_id,
            escrow_contract_id,
            permissions_contract_id,
        }
    }

    fn order_id(&self) -> BytesN<32> {
        BytesN::from_array(&self.env, &[1u8; 32])
    }
}

/// Simulates a delegated purchase: agent executes spend via permissions, then buyer deposits.
fn delegated_deposit(t: &TestEnv, amount: i128, timeout_ledgers: u32) -> u64 {
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);

    perm_client.execute_spend(&t.buyer, &t.agent, &amount, &t.seller);
    escrow_client.deposit(
        &t.buyer,
        &t.seller,
        &t.token_contract_id,
        &amount,
        &t.order_id(),
        &timeout_ledgers,
        &None,
        &None,
    )
}

/// Attempts a delegated purchase: checks permissions and executes spend, then buyer deposits into escrow.
fn try_delegated_deposit(
    t: &TestEnv,
    amount: i128,
    timeout_ledgers: u32,
) -> Result<u64, PermissionError> {
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);

    match perm_client.try_execute_spend(&t.buyer, &t.agent, &amount, &t.seller) {
        Ok(Ok(())) => Ok(escrow_client.deposit(
            &t.buyer,
            &t.seller,
            &t.token_contract_id,
            &amount,
            &t.order_id(),
            &timeout_ledgers,
            &None,
            &None,
        )),
        Err(Ok(e)) => Err(e),
        _ => Err(PermissionError::Unauthorized),
    }
}

#[test]
fn test_permission_checked_before_escrow_fund_fails_without_permission() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);

    // Agent tries to spend without a granted permission.
    let result = perm_client.try_execute_spend(&t.buyer, &t.agent, &200, &t.seller);
    assert_eq!(
        result,
        Err(Ok(delego_permissions::PermissionError::PermissionNotFound))
    );
}

#[test]
fn test_permission_checked_before_escrow_fund_fails_exceeding_limit() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);

    let limit_total = 1000i128;
    let limit_per_tx = 500i128;
    let ttl_ledgers = 36000u32;
    let merchants = Vec::<soroban_sdk::Address>::new(&t.env);

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    // Exceeds per-tx limit of 500.
    assert_eq!(
        perm_client.try_execute_spend(&t.buyer, &t.agent, &600, &t.seller),
        Err(Ok(delego_permissions::PermissionError::ExceedsPerTxLimit))
    );
}

#[test]
fn test_permission_checked_before_escrow_fund_succeeds() {
    let t = TestEnv::setup();
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);

    let limit_total = 1000i128;
    let limit_per_tx = 500i128;
    let ttl_ledgers = 36000u32;
    let merchants = Vec::<soroban_sdk::Address>::new(&t.env);

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    let escrow_id = delegated_deposit(&t, 400, 3600);

    assert_eq!(escrow_id, 1);
    let record = escrow_client.get_escrow(&escrow_id);
    assert_eq!(record.amount, 400);
}

#[test]
fn test_end_to_end_delegated_purchase() {
    let t = TestEnv::setup();
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let token_client = soroban_sdk::token::Client::new(&t.env, &t.token_contract_id);

    let limit_total = 1000i128;
    let limit_per_tx = 500i128;
    let ttl_ledgers = 36000u32;
    let mut merchants = Vec::<soroban_sdk::Address>::new(&t.env);
    merchants.push_back(t.seller.clone());

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    let escrow_id = delegated_deposit(&t, 400, 3600);

    assert_eq!(token_client.balance(&t.buyer), 9600);
    assert_eq!(token_client.balance(&t.escrow_contract_id), 400);
    assert_eq!(token_client.balance(&t.seller), 0);

    escrow_client.release(&escrow_id, &t.buyer, &t.seller);

    assert_eq!(token_client.balance(&t.buyer), 9600);
    assert_eq!(token_client.balance(&t.escrow_contract_id), 0);
    assert_eq!(token_client.balance(&t.seller), 400);

    let record = escrow_client.get_escrow(&escrow_id);
    assert!(matches!(record.status, EscrowStatus::Released));
}

/// Simulates the recommended v1 escrow/reputation integration (issue #18):
/// an authorized backend indexer observes the escrow's release and reports
/// the outcome to the reputation contract, rather than escrow calling
/// reputation directly.
#[test]
fn test_reputation_recorded_after_escrow_release() {
    let t = TestEnv::setup();
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);

    let reputation_admin = Address::generate(&t.env);
    let reputation_contract_id = t.env.register(
        ReputationContract,
        (
            reputation_admin.clone(),
            ReputationConfig {
                decay_window_seconds: 90 * 24 * 60 * 60,
                min_transactions_threshold: 1,
                dispute_penalty_bps: 500,
                freeze_threshold_flags: 3,
            },
        ),
    );
    let reputation_client = ReputationContractClient::new(&t.env, &reputation_contract_id);

    let limit_total = 1000i128;
    let limit_per_tx = 500i128;
    let ttl_ledgers = 36000u32;
    let mut merchants = Vec::<Address>::new(&t.env);
    merchants.push_back(t.seller.clone());
    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    let escrow_id = delegated_deposit(&t, 400, 3600);
    escrow_client.release(&escrow_id, &t.buyer, &t.seller);

    let released = escrow_client.get_escrow(&escrow_id);
    assert!(matches!(released.status, EscrowStatus::Released));

    // Backend indexer relays the observed outcome to the reputation contract.
    reputation_client.record_transaction(
        &reputation_admin,
        &escrow_id,
        &t.seller,
        &t.buyer,
        &released.amount,
        &TransactionOutcome::Released,
    );

    let reputation = reputation_client.get_reputation(&t.seller);
    assert_eq!(reputation.total_transactions, 1);
    assert_eq!(reputation.successful_transactions, 1);
    assert_eq!(reputation.score, 10_000);

    // The buyer, as counterparty, may now rate the seller for this escrow.
    reputation_client.rate_entity(&t.buyer, &escrow_id, &t.seller, &9500u32);
    let breakdown = reputation_client.get_reputation_breakdown(&t.seller, &0u32, &10u32);
    assert_eq!(breakdown.get(0).unwrap().rating, Some(9500u32));
}

#[test]
fn test_permission_revoked_after_spend_before_escrow_deposit_fails() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);

    // Arrange: Grant permission with sufficient allowance.
    let limit_total = 1000i128;
    let limit_per_tx = 500i128;
    let ttl_ledgers = 36000u32;
    let merchants = Vec::<Address>::new(&t.env);

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    // Act 1: Agent executes spend within limits.
    perm_client.execute_spend(&t.buyer, &t.agent, &300, &t.seller);
    let perm_record = perm_client.get_permission(&t.buyer, &t.agent);
    assert_eq!(perm_record.spent, 300);

    // Act 2: Owner revokes the permission before escrow deposit.
    perm_client.revoke(&t.buyer, &t.agent);

    // Assert: Permission is no longer active and subsequent spend/deposit fails.
    assert!(!perm_client.is_active(&t.buyer, &t.agent));
    let revoked_record = perm_client.get_permission(&t.buyer, &t.agent);
    assert_eq!(revoked_record.status, PermissionStatus::Revoked);

    let spend_result = perm_client.try_execute_spend(&t.buyer, &t.agent, &200, &t.seller);
    assert_eq!(spend_result, Err(Ok(PermissionError::Unauthorized)));

    let deposit_result = try_delegated_deposit(&t, 200, 3600);
    assert_eq!(deposit_result, Err(PermissionError::Unauthorized));

    assert!(escrow_client.try_get_escrow(&1).is_err());
}

#[test]
fn test_permission_paused_during_flow() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);

    // Arrange: Grant permission and execute first spend + deposit successfully.
    let limit_total = 1000i128;
    let limit_per_tx = 500i128;
    let ttl_ledgers = 36000u32;
    let merchants = Vec::<Address>::new(&t.env);

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    let escrow_id_1 = delegated_deposit(&t, 200, 3600);
    assert_eq!(escrow_id_1, 1);
    let perm_1 = perm_client.get_permission(&t.buyer, &t.agent);
    assert_eq!(perm_1.spent, 200);

    // Act 1: Pause the permission mid-flow.
    perm_client.pause(&t.buyer, &t.agent);

    // Assert 1: Permission is paused and subsequent spends fail.
    assert!(!perm_client.is_active(&t.buyer, &t.agent));
    let paused_record = perm_client.get_permission(&t.buyer, &t.agent);
    assert_eq!(paused_record.status, PermissionStatus::Paused);

    let spend_result = perm_client.try_execute_spend(&t.buyer, &t.agent, &200, &t.seller);
    assert_eq!(spend_result, Err(Ok(PermissionError::PermissionPaused)));

    let deposit_result = try_delegated_deposit(&t, 200, 3600);
    assert_eq!(deposit_result, Err(PermissionError::PermissionPaused));

    // Act 2: Resume the permission.
    perm_client.resume(&t.buyer, &t.agent);

    // Assert 2: Permission is active again and spend/deposit succeeds.
    assert!(perm_client.is_active(&t.buyer, &t.agent));
    let resumed_record = perm_client.get_permission(&t.buyer, &t.agent);
    assert_eq!(resumed_record.status, PermissionStatus::Active);

    let escrow_id_2 = delegated_deposit(&t, 200, 3600);
    assert_eq!(escrow_id_2, 2);
    let escrow_record_2 = escrow_client.get_escrow(&escrow_id_2);
    assert_eq!(escrow_record_2.amount, 200);

    let perm_final = perm_client.get_permission(&t.buyer, &t.agent);
    assert_eq!(perm_final.spent, 400);
}

#[test]
fn test_merchant_restriction_enforcement() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);

    // Arrange: Whitelist only seller A.
    let seller_a = t.seller.clone();
    let seller_b = Address::generate(&t.env);

    let limit_total = 1000i128;
    let limit_per_tx = 500i128;
    let ttl_ledgers = 36000u32;
    let mut merchants = Vec::<Address>::new(&t.env);
    merchants.push_back(seller_a.clone());

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    // Act & Assert 1: Attempt spend/deposit to unwhitelisted seller B fails.
    let spend_result = perm_client.try_execute_spend(&t.buyer, &t.agent, &200, &seller_b);
    assert_eq!(spend_result, Err(Ok(PermissionError::MerchantNotAllowed)));

    let can_spend_result = perm_client.try_can_spend(&t.buyer, &t.agent, &200, &seller_b);
    assert_eq!(
        can_spend_result,
        Err(Ok(PermissionError::MerchantNotAllowed))
    );

    // Act & Assert 2: Deposit to allowed seller A succeeds.
    let escrow_id = delegated_deposit(&t, 200, 3600);
    assert_eq!(escrow_id, 1);

    let record = escrow_client.get_escrow(&escrow_id);
    assert_eq!(record.amount, 200);
    assert_eq!(record.seller, seller_a);

    let perm = perm_client.get_permission(&t.buyer, &t.agent);
    assert_eq!(perm.spent, 200);
}

#[test]
fn test_batch_operations_across_contracts() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);
    let token_client = soroban_sdk::token::Client::new(&t.env, &t.token_contract_id);

    // Arrange: Grant permission with high total limit.
    let limit_total = 5000i128;
    let limit_per_tx = 2000i128;
    let ttl_ledgers = 36000u32;
    let merchants = Vec::<Address>::new(&t.env);

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    let amounts = [300i128, 400i128, 500i128];
    let total_spent: i128 = 1200;

    // Act 1: Execute multiple spends across contracts.
    for &amount in amounts.iter() {
        perm_client.execute_spend(&t.buyer, &t.agent, &amount, &t.seller);
    }

    // Verify cumulative allowance is correctly decremented.
    let perm = perm_client.get_permission(&t.buyer, &t.agent);
    assert_eq!(perm.spent, total_spent);
    assert_eq!(perm.limit_total - perm.spent, 3800);

    // Act 2: Use batch_deposit to create several escrows corresponding to the spends.
    let mut orders = Vec::new(&t.env);
    for (i, &amount) in amounts.iter().enumerate() {
        let order_id = BytesN::from_array(&t.env, &[(i as u8) + 1; 32]);
        orders.push_back(BatchDepositParams {
            seller: t.seller.clone(),
            token: t.token_contract_id.clone(),
            amount,
            order_id,
            timeout_ledgers: 3600,
            order_hash: None,
            schema: None,
        });
    }

    let escrow_ids = escrow_client.batch_deposit(&t.buyer, &orders);

    // Assert: Verify all escrows were created with correct amounts and balances updated.
    assert_eq!(escrow_ids.len(), 3);
    assert_eq!(escrow_ids.get(0).unwrap(), 1);
    assert_eq!(escrow_ids.get(1).unwrap(), 2);
    assert_eq!(escrow_ids.get(2).unwrap(), 3);

    assert_eq!(escrow_client.get_escrow(&1).amount, 300);
    assert_eq!(escrow_client.get_escrow(&2).amount, 400);
    assert_eq!(escrow_client.get_escrow(&3).amount, 500);

    assert_eq!(token_client.balance(&t.buyer), 10000 - total_spent);
    assert_eq!(token_client.balance(&t.escrow_contract_id), total_spent);
}

#[test]
fn test_partial_release_reduces_escrow_state_correctly() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let escrow_client = EscrowContractClient::new(&t.env, &t.escrow_contract_id);
    let token_client = soroban_sdk::token::Client::new(&t.env, &t.token_contract_id);

    // Arrange: Grant permission and deposit 500 into escrow.
    let limit_total = 1000i128;
    let limit_per_tx = 1000i128;
    let ttl_ledgers = 36000u32;
    let merchants = Vec::<Address>::new(&t.env);

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    let escrow_id = delegated_deposit(&t, 500, 3600);
    assert_eq!(escrow_id, 1);
    assert_eq!(token_client.balance(&t.escrow_contract_id), 500);
    assert_eq!(token_client.balance(&t.seller), 0);

    // Act: Partial-release 200 to the seller.
    let result = escrow_client.partial_release(&escrow_id, &t.buyer, &200);

    // Assert: PartialReleaseResult reflects the partial release.
    assert_eq!(result.released, 200);
    assert_eq!(result.remaining, 300);
    assert!(!result.fully_released);

    // Verify the stored escrow record shows released_amount = 200, remaining balance = 300, and active status.
    let record = escrow_client.get_escrow(&escrow_id);
    assert_eq!(record.released_amount, 200);
    assert_eq!(record.amount - record.released_amount, 300);
    assert_eq!(record.status, EscrowStatus::Funded);

    // Verify token transfers: seller received 200, escrow contract retains 300.
    assert_eq!(token_client.balance(&t.seller), 200);
    assert_eq!(token_client.balance(&t.escrow_contract_id), 300);
}

#[test]
fn test_permission_expiry_between_grant_and_spend() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);

    // Arrange: Grant permission with a very short TTL.
    let limit_total = 1000i128;
    let limit_per_tx = 500i128;
    let ttl_ledgers = 10u32;
    let merchants = Vec::<Address>::new(&t.env);

    perm_client.grant(
        &t.buyer,
        &t.agent,
        &limit_total,
        &limit_per_tx,
        &merchants,
        &ttl_ledgers,
    );

    // Permission is active before expiration.
    assert!(perm_client.is_active(&t.buyer, &t.agent));
    assert_eq!(
        perm_client.try_can_spend(&t.buyer, &t.agent, &200, &t.seller),
        Ok(Ok(()))
    );

    // Act: Advance the ledger sequence past the expiry.
    let current_seq = t.env.ledger().sequence();
    t.env.ledger().with_mut(|li| {
        li.sequence_number = current_seq + ttl_ledgers + 1;
    });

    // Assert: Permission is no longer active, and spend attempt fails with Expired.
    assert!(!perm_client.is_active(&t.buyer, &t.agent));

    let spend_result = perm_client.try_execute_spend(&t.buyer, &t.agent, &200, &t.seller);
    assert_eq!(spend_result, Err(Ok(PermissionError::Expired)));

    let can_spend_result = perm_client.try_can_spend(&t.buyer, &t.agent, &200, &t.seller);
    assert_eq!(can_spend_result, Err(Ok(PermissionError::Expired)));

    let deposit_result = try_delegated_deposit(&t, 200, 3600);
    assert_eq!(deposit_result, Err(PermissionError::Expired));
}

// ------------------------------------------------------------------------
// Security-control coverage: velocity, relayer replay, and multi-owner
// quorum, wired into the same cross-contract suite as the escrow/permission
// happy paths above. Whitelist gating end-to-end is already covered by
// `test_merchant_restriction_enforcement`.
// ------------------------------------------------------------------------

#[test]
fn test_second_velocity_spend_fails() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);

    let merchants = Vec::<Address>::new(&t.env);
    perm_client.grant(&t.buyer, &t.agent, &1000, &500, &merchants, &36000u32);

    perm_client.set_admin(&t._admin);
    perm_client.set_velocity_limit(&t._admin, &50u32);

    // First spend succeeds and records the current ledger for velocity tracking.
    perm_client.execute_spend(&t.buyer, &t.agent, &100, &t.seller);

    // A second spend before the configured interval has elapsed is rejected.
    let second = perm_client.try_execute_spend(&t.buyer, &t.agent, &100, &t.seller);
    assert_eq!(second, Err(Ok(PermissionError::VelocityLimitExceeded)));

    // Advancing past the interval allows spending again.
    let current_seq = t.env.ledger().sequence();
    t.env.ledger().with_mut(|li| {
        li.sequence_number = current_seq + 51;
    });
    perm_client.execute_spend(&t.buyer, &t.agent, &100, &t.seller);
    assert_eq!(perm_client.get_permission(&t.buyer, &t.agent).spent, 200);
}

#[test]
fn test_relayed_spend_replay_with_old_nonce_reverts() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let relayer = Address::generate(&t.env);

    let merchants = Vec::<Address>::new(&t.env);
    perm_client.grant(&t.buyer, &t.agent, &1000, &500, &merchants, &36000u32);

    let (signing_key, public_key) = test_keypair(&t.env, 7);
    perm_client.set_relayer_key(&t.agent, &public_key);

    let expiration_ledger = t.env.ledger().sequence() + 1000;
    let message = RelayedSpendMessage {
        owner: t.buyer.clone(),
        delegate: t.agent.clone(),
        merchant: t.seller.clone(),
        amount: 100,
        nonce: 0,
        expiration_ledger,
        epoch: 0,
    };
    let signature = sign_relayed_spend(&t.env, &t.permissions_contract_id, &signing_key, message);

    perm_client.execute_spend_via_relayer(
        &relayer,
        &t.buyer,
        &t.agent,
        &100,
        &t.seller,
        &0u64,
        &expiration_ledger,
        &0u32,
        &signature,
    );
    assert_eq!(perm_client.get_relayer_nonce(&t.buyer, &t.agent), 1);

    // Replaying the same signed message (nonce 0 again) is rejected — the
    // delegate's expected nonce has already advanced to 1.
    let replay = perm_client.try_execute_spend_via_relayer(
        &relayer,
        &t.buyer,
        &t.agent,
        &100,
        &t.seller,
        &0u64,
        &expiration_ledger,
        &0u32,
        &signature,
    );
    assert_eq!(replay, Err(Ok(PermissionError::InvalidNonce)));
}

#[test]
fn test_multi_owner_spend_enforces_quorum() {
    let t = TestEnv::setup();
    let perm_client = PermissionsContractClient::new(&t.env, &t.permissions_contract_id);
    let owner_b = Address::generate(&t.env);
    let owner_c = Address::generate(&t.env);

    let mut owners = Vec::<Address>::new(&t.env);
    owners.push_back(t.buyer.clone());
    owners.push_back(owner_b.clone());
    owners.push_back(owner_c.clone());
    let merchants = Vec::<Address>::new(&t.env);

    perm_client.grant_multi_owner(
        &t.buyer, &owners, &t.agent, &1000, &500, &merchants, &36000u32, &2u32,
    );

    // A single signer cannot satisfy a 2-of-3 threshold.
    let mut one_signer = Vec::<Address>::new(&t.env);
    one_signer.push_back(t.buyer.clone());
    let under_quorum =
        perm_client.try_execute_spend_multi(&t.buyer, &t.agent, &one_signer, &100, &t.seller);
    assert_eq!(
        under_quorum,
        Err(Ok(PermissionError::InsufficientSignatures))
    );

    // Two of the three registered owners satisfies the threshold.
    let mut two_signers = Vec::<Address>::new(&t.env);
    two_signers.push_back(t.buyer.clone());
    two_signers.push_back(owner_b.clone());
    perm_client.execute_spend_multi(&t.buyer, &t.agent, &two_signers, &100, &t.seller);

    let record = perm_client.get_multi_permission(&t.buyer, &t.agent);
    assert_eq!(record.spent, 100);
}

/// Cross-contract error-code allocation.
///
/// The bridge-facing error space is a single numeric `u32` code space. Each
/// contract owns a disjoint numeric range:
///
/// | Contract      | Error enum          | Range          |
/// |---------------|---------------------|----------------|
/// | Escrow        | `EscrowError`       | 1_000..=1_999  |
/// | Permissions   | `PermissionError`   | 2_000..=2_999  |
/// | Reputation    | `ReputationError`   | 3_000..=3_999  |
/// | Delegation    | `DelegationError`   | 4_000..=4_999  |
/// | Marketplace   | `MarketplaceError`  | 5_000..=5_999  |
///
/// The tests below verify: (1) each contract's codes fall strictly within its
/// allocated range, and (2) no code appears in more than one contract's enum.
fn collect_error_codes<T>() -> std::vec::Vec<u32>
where
    T: TryFrom<InvokeError>,
{
    // Scan 0..=9_999 so every variant of every enum is discovered
    // dynamically -- newly added variants (e.g. PermissionError 2001..=2500,
    // ReputationError 3001..=3046, DelegationError 4001..=4032,
    // MarketplaceError 5001..=5065+) are covered without editing a list.
    (0..=9_999u32)
        .filter(|&code| T::try_from(InvokeError::Contract(code)).is_ok())
        .collect()
}

/// Canonical disjoint ranges per contract (issue #269).
const ERROR_CODE_RANGES: &[(&str, u32, u32)] = &[
    ("escrow", 1, 1_999),
    ("permissions", 2_000, 2_999),
    ("reputation", 3_000, 3_999),
    ("delegation", 4_000, 4_999),
    ("marketplace", 5_000, 5_999),
];

#[test]
fn test_error_codes_are_unique_across_contracts() {
    let error_codes = [
        ("escrow", collect_error_codes::<EscrowError>()),
        ("permissions", collect_error_codes::<PermissionError>()),
        ("reputation", collect_error_codes::<ReputationError>()),
        ("delegation", collect_error_codes::<DelegationError>()),
        ("marketplace", collect_error_codes::<MarketplaceError>()),
    ];

    let mut seen = std::collections::BTreeSet::new();
    for (contract_name, codes) in &error_codes {
        assert!(
            !codes.is_empty(),
            "{contract_name} must expose at least one error code"
        );
        for &code in codes {
            assert!(
                seen.insert(code),
                "error code {code} is shared between contracts (found duplicate in {contract_name})"
            );
        }
    }
}

#[test]
fn test_error_codes_are_in_allocated_ranges() {
    // Each contract's codes must fall strictly within its assigned range.
    let contract_codes: &[(&str, std::vec::Vec<u32>, u32, u32)] = &[
        ("escrow", collect_error_codes::<EscrowError>(), 1, 1_999),
        (
            "permissions",
            collect_error_codes::<PermissionError>(),
            2_000,
            2_999,
        ),
        (
            "reputation",
            collect_error_codes::<ReputationError>(),
            3_000,
            3_999,
        ),
        (
            "delegation",
            collect_error_codes::<DelegationError>(),
            4_000,
            4_999,
        ),
        (
            "marketplace",
            collect_error_codes::<MarketplaceError>(),
            5_000,
            5_999,
        ),
    ];

    for (name, codes, lo, hi) in contract_codes {
        assert!(
            !codes.is_empty(),
            "{name} must expose at least one error code"
        );
        for &code in codes {
            assert!(
                (*lo..=*hi).contains(&code),
                "{name} error code {code} is outside its allocated range {lo}..={hi}"
            );
        }
    }
}

/// Guards against the dynamic scan silently missing a whole block of codes:
/// each contract's enum must expose its first allocated code.
#[test]
fn test_error_code_scan_covers_each_contract_range() {
    let first_codes = [
        ("permissions", collect_error_codes::<PermissionError>(), 2_001u32),
        ("reputation", collect_error_codes::<ReputationError>(), 3_001),
        ("delegation", collect_error_codes::<DelegationError>(), 4_001),
        ("marketplace", collect_error_codes::<MarketplaceError>(), 5_001),
    ];
    for (name, codes, first) in &first_codes {
        assert!(
            codes.contains(first),
            "{name} error scan must include its first allocated code {first}"
        );
    }
}

#[test]
fn test_error_code_ranges_are_pairwise_disjoint() {
    // Verify the ALLOCATED ranges themselves do not overlap.
    let mut sorted = ERROR_CODE_RANGES.to_vec();
    sorted.sort_by_key(|&(_, lo, _)| lo);
    for pair in sorted.windows(2) {
        let (name_a, _lo_a, hi_a) = pair[0];
        let (name_b, lo_b, _hi_b) = pair[1];
        assert!(
            hi_a < lo_b,
            "error ranges overlap: {name_a} ends at {hi_a}, but {name_b} starts at {lo_b}"
        );
    }
}

/// Escrow principal used for every fuzz-created escrow. Kept well below
/// [`delego_escrow::DUAL_CONTROL_THRESHOLD`] so generated releases never hit
/// the dual-control gate, and above the fixture's `min_amount`.
const FUZZ_ESCROW_AMOUNT: i128 = 100;

/// Partial-release slice exercised by the randomized suite (issue #895).
const FUZZ_PARTIAL_RELEASE_AMOUNT: i128 = 60;

/// Partial-refund slice exercised by the randomized suite (issue #895).
const FUZZ_PARTIAL_REFUND_AMOUNT: i128 = 40;

/// Non-zero platform fee (5%) deployed for the randomized suite. The escrow
/// constructor rejects anything above 1_000 bps, so this stays deployable.
const FUZZ_FEE_BPS: u32 = 500;

/// Minimum fee floor the escrow constructor bakes into [`delego_escrow`]'s
/// `FeeConfig` when the deploy config passes zero, mirroring
/// `DEFAULT_MIN_FEE_STROOPS`.
const FUZZ_MIN_FEE_FLOOR_STROOPS: i128 = 1;

/// Fee ceiling: zero disables the cap, matching the fuzz fixture's config.
const FUZZ_MAX_FEE_CEILING_STROOPS: i128 = 0;

/// Mirrors the escrow contract's single-treasury fee derivation
/// (`bps_fee` pro-rata split, then the minimum-fee floor clamp, then the
/// optional ceiling clamp) for one released slice.
///
/// The fuzz fixture configures no volume fee tiers, referral attributions,
/// or multi-treasury distribution, so the effective basis points are always
/// the constructor's `fee_bps` and the whole fee lands in the single
/// configured treasury — which is exactly what this helper predicts.
fn expected_release_fee(amount: i128) -> i128 {
    let bps = i128::from(FUZZ_FEE_BPS);
    let pro_rata = (amount / 10_000) * bps + ((amount % 10_000) * bps) / 10_000;
    let floored = if FUZZ_FEE_BPS > 0 && amount > 0 && pro_rata < FUZZ_MIN_FEE_FLOOR_STROOPS {
        FUZZ_MIN_FEE_FLOOR_STROOPS.min(amount)
    } else {
        pro_rata
    };
    if FUZZ_MAX_FEE_CEILING_STROOPS > 0 && floored > FUZZ_MAX_FEE_CEILING_STROOPS {
        FUZZ_MAX_FEE_CEILING_STROOPS
    } else {
        floored
    }
}

/// Randomized cross-contract escrow lifecycle test (#524, extended by #895).
/// One generated sequence contains 10,000 calls; invalid actions are
/// deliberately included and must leave the accounting invariants unchanged.
///
/// Invariants asserted after every generated action:
/// 1. Escrow-held tokens equal the remaining principal of the current escrow,
///    counted only while its status still holds funds (`Funded`, `Disputed`,
///    and the other fund-holding intermediate states). A `Created` escrow is
///    an unfunded intent and contributes zero — the bug this suite pinched.
/// 2. Treasury tokens equal the sum of release fees accrued so far, predicted
///    by [`expected_release_fee`]; refunds and dispute awards are fee-free.
/// 3. Buyer + seller + treasury + mediator/admin + escrow balances equal the
///    total minted supply, so no action — valid or rejected — can mint,
///    lose, or strand tokens.
proptest! {
    #![proptest_config(ProptestConfig { cases: 1, max_shrink_iters: 0, .. ProptestConfig::default() })]
    #[test]
    fn randomized_escrow_actions_preserve_token_conservation(actions in prop::collection::vec(any::<u8>(), 10_000)) {
        let t = TestEnv::setup_with_fee(FUZZ_FEE_BPS);
        let escrow = EscrowContractClient::new(&t.env, &t.escrow_contract_id);
        let token = soroban_sdk::token::Client::new(&t.env, &t.token_contract_id);
        let asset_admin = soroban_sdk::token::StellarAssetClient::new(&t.env, &t.token_contract_id);
        let mut current: Option<u64> = None;
        let mut next_order = 1u32;
        let mut total_minted: i128 = 10_000;
        let mut fees_accrued: i128 = 0;

        for action in actions {
            // Released fees settle to the treasury permanently, so the buyer's
            // working float shrinks over a long run. Top it up (and track the
            // minted total) so `fund`/`deposit` failures late in the sequence
            // stay genuine rejections rather than balance exhaustion.
            if token.balance(&t.buyer) < 2 * FUZZ_ESCROW_AMOUNT {
                asset_admin.mint(&t.buyer, &1_000);
                total_minted += 1_000;
            }

            if current.is_none() && action % 9 == 0 {
                let mut order = [0u8; 32];
                order[..4].copy_from_slice(&next_order.to_be_bytes());
                next_order = next_order.wrapping_add(1);
                let order_id = BytesN::from_array(&t.env, &order);
                if let Ok(Ok(id)) = escrow.try_create(&t.buyer, &t.seller, &t.token_contract_id, &FUZZ_ESCROW_AMOUNT, &order_id, &1, &None, &None) {
                    current = Some(id);
                }
            } else if let Some(id) = current {
                match action % 9 {
                    1 => { let _ = escrow.try_fund(&id, &t.buyer); }
                    2 => { let _ = escrow.try_dispute(&id, &t.buyer); }
                    3 => {
                        // Full release: the fee is charged on the slice being
                        // settled, so read the remaining principal first.
                        let record = escrow.get_escrow(&id);
                        let slice = record.amount - record.released_amount - record.refunded_amount;
                        if let Ok(Ok(true)) = escrow.try_release(&id, &t.buyer, &t.seller) {
                            fees_accrued += expected_release_fee(slice);
                        }
                        // Recycle seller proceeds so the generated run can
                        // exercise many independent escrows without exhausting
                        // the fixture's initial token supply.
                        let seller_balance = token.balance(&t.seller);
                        if seller_balance > 0 {
                            token.transfer(&t.seller, &t.buyer, &seller_balance);
                        }
                    }
                    4 => {
                        // Partial release keeps the escrow active with the
                        // unreleased remainder still held on-chain.
                        if let Ok(Ok(_)) = escrow.try_partial_release(&id, &t.buyer, &FUZZ_PARTIAL_RELEASE_AMOUNT) {
                            fees_accrued += expected_release_fee(FUZZ_PARTIAL_RELEASE_AMOUNT);
                        }
                        let seller_balance = token.balance(&t.seller);
                        if seller_balance > 0 {
                            token.transfer(&t.seller, &t.buyer, &seller_balance);
                        }
                    }
                    5 => {
                        // Partial refund returns tokens to the buyer without
                        // any platform fee; status stays `Funded` until the
                        // remaining balance reaches zero.
                        let _ = escrow.try_partial_refund(&id, &t.seller, &FUZZ_PARTIAL_REFUND_AMOUNT);
                    }
                    6 => {
                        let timeout = escrow.get_escrow(&id).timeout_ledger;
                        t.env.ledger().with_mut(|l| l.sequence_number = l.sequence_number.max(timeout));
                        let _ = escrow.try_refund(&id, &t.buyer);
                    }
                    7 => {
                        let _ = escrow.try_resolve_dispute_split(&id, &t._admin, &delego_escrow::DisputeResolutionAward {
                            buyer_amount: FUZZ_ESCROW_AMOUNT,
                            seller_amount: 0,
                            mediator_fee: 0,
                            mediator_address: t._admin.clone(),
                        });
                    }
                    8 => {
                        t.env.ledger().with_mut(|l| l.sequence_number = l.sequence_number.saturating_add(11));
                        let _ = escrow.try_cancel(&id, &t.seller, &soroban_sdk::symbol_short!("fuzz"));
                    }
                    _ => {
                        // Time-only action: advances the ledger so timeout- and
                        // lockout-gated branches become reachable in later
                        // iterations without mutating any balances.
                        t.env.ledger().with_mut(|l| l.sequence_number = l.sequence_number.saturating_add(11));
                    }
                }
                let record = escrow.get_escrow(&id);
                if matches!(
                    record.status,
                    EscrowStatus::Released
                        | EscrowStatus::Refunded
                        | EscrowStatus::Cancelled
                        | EscrowStatus::CancelledByMutualConsent
                        | EscrowStatus::SettledWithPartialRefund
                ) {
                    current = None;
                }
            }

            // Only funded/disputed (and the other fund-holding intermediate)
            // escrows still custody tokens: a `Created` escrow is an unfunded
            // intent, and terminal escrows have already disbursed everything.
            // Release fees are transferred out at settlement time, so the
            // escrow balance always equals the remaining principal exactly.
            let active_balance = current
                .map(|id| {
                    let record = escrow.get_escrow(&id);
                    match record.status {
                        EscrowStatus::Funded
                        | EscrowStatus::Disputed
                        | EscrowStatus::Inspection
                        | EscrowStatus::InitialRuling => {
                            record.amount - record.released_amount - record.refunded_amount
                        }
                        _ => 0,
                    }
                })
                .unwrap_or(0);
            prop_assert_eq!(
                token.balance(&t.escrow_contract_id),
                active_balance,
                "escrow token balance must equal the remaining principal of fund-holding escrows"
            );
            prop_assert_eq!(
                token.balance(&t.treasury),
                fees_accrued,
                "treasury token balance must equal the accrued release fees"
            );
            let conserved = token.balance(&t.buyer)
                + token.balance(&t.seller)
                + token.balance(&t.treasury)
                + token.balance(&t._admin)
                + token.balance(&t.escrow_contract_id);
            prop_assert_eq!(
                conserved,
                total_minted,
                "buyer + seller + treasury + mediator + escrow balances must equal the minted supply"
            );
        }
    }
}
